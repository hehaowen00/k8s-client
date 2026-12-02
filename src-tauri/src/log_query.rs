//! Time-window and search filtering for MCP log reads. The pod log API has no end time and no
//! search, so both are applied here while the stream is read.

use std::collections::VecDeque;

use futures::{Stream, StreamExt};
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use regex::Regex;

pub struct LogQuery {
    /// Lines after this are dropped and reading stops. Requires the stream to carry timestamps.
    pub until: Option<Timestamp>,
    pub pattern: Option<Regex>,
    /// Lines shown before and after each match.
    pub context: usize,
    /// Keep the last `tail` lines of the window.
    pub tail: usize,
    /// Never read more than this many lines from the stream.
    pub max_fetch: usize,
    /// Keep the RFC 3339 prefix on each line.
    pub timestamps: bool,
}

pub struct LogResult {
    pub lines: Vec<String>,
    pub fetched: usize,
    pub matched: Option<usize>,
    /// Stopped at `max_fetch` before reaching `until`; holds the time of the last line read.
    pub capped_at: Option<String>,
}

/// "15m", "2h", "1d", "90s" (that long ago) or an RFC 3339 time.
pub fn parse_time(s: &str, now: Timestamp) -> Result<Timestamp, String> {
    let bad = || format!("invalid time \"{s}\": use e.g. 15m, 2h, 1d or 2024-05-01T10:00:00Z");
    if let Ok(t) = s.parse::<Timestamp>() {
        return Ok(t);
    }
    let unit = s.chars().last().ok_or_else(bad)?;
    let n: i64 = s[..s.len() - unit.len_utf8()].parse().map_err(|_| bad())?;
    let secs = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return Err(bad()),
    };
    let ago = n.checked_mul(secs).filter(|v| *v >= 0).ok_or_else(bad)?;
    now.checked_sub(SignedDuration::from_secs(ago))
        .map_err(|_| bad())
}

fn split_ts(line: &str) -> (Option<Timestamp>, &str) {
    match line.split_once(' ') {
        Some((ts, rest)) => match ts.parse::<Timestamp>() {
            Ok(t) => (Some(t), rest),
            Err(_) => (None, line),
        },
        None => (None, line),
    }
}

pub async fn run<S>(mut stream: S, q: &LogQuery) -> std::io::Result<LogResult>
where
    S: Stream<Item = std::io::Result<String>> + Unpin,
{
    let mut window: VecDeque<String> = VecDeque::with_capacity(q.tail.min(4096));
    let mut fetched = 0;
    let mut last_ts = None;
    let mut reached_end = false;
    while fetched < q.max_fetch {
        let Some(line) = stream.next().await.transpose()? else {
            reached_end = true;
            break;
        };
        fetched += 1;
        let (ts, rest) = split_ts(&line);
        if let (Some(until), Some(t)) = (q.until, ts) {
            if t > until {
                reached_end = true;
                break;
            }
            last_ts = Some(t);
        }
        let kept = if q.timestamps || ts.is_none() {
            line.clone()
        } else {
            rest.to_string()
        };
        if window.len() == q.tail {
            window.pop_front();
        }
        window.push_back(kept);
    }
    let capped_at = match (q.until, reached_end) {
        (Some(_), false) => Some(last_ts.map(|t| t.to_string()).unwrap_or_default()),
        _ => None,
    };

    let Some(re) = &q.pattern else {
        return Ok(LogResult {
            lines: window.into(),
            fetched,
            matched: None,
            capped_at,
        });
    };
    let window: Vec<String> = window.into();
    let mut lines = Vec::new();
    let mut matched = 0;
    // Index one past the last line emitted.
    let mut shown_to = 0;
    let mut after = 0;
    for (i, line) in window.iter().enumerate() {
        if re.is_match(line) {
            matched += 1;
            let from = i.saturating_sub(q.context).max(shown_to);
            if from > shown_to && !lines.is_empty() {
                lines.push("--".to_string());
            }
            lines.extend(window[from..=i].iter().cloned());
            shown_to = i + 1;
            after = q.context;
        } else if after > 0 && i == shown_to {
            lines.push(line.clone());
            shown_to = i + 1;
            after -= 1;
        }
    }
    Ok(LogResult {
        lines,
        fetched,
        matched: Some(matched),
        capped_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q() -> LogQuery {
        LogQuery {
            until: None,
            pattern: None,
            context: 0,
            tail: 100,
            max_fetch: 100,
            timestamps: false,
        }
    }

    async fn go(input: &[&str], q: &LogQuery) -> LogResult {
        let s = futures::stream::iter(input.iter().map(|l| Ok(l.to_string())));
        run(s, q).await.unwrap()
    }

    #[tokio::test]
    async fn grep_with_context() {
        let input = ["a", "b", "ERR 1", "c", "d", "e", "ERR 2", "f"];
        let q = LogQuery {
            pattern: Some(Regex::new("ERR").unwrap()),
            context: 1,
            ..q()
        };
        let r = go(&input, &q).await;
        assert_eq!(r.lines, ["b", "ERR 1", "c", "--", "e", "ERR 2", "f"]);
        assert_eq!(r.matched, Some(2));
    }

    #[tokio::test]
    async fn until_stops_and_strips_timestamps() {
        let input = [
            "2024-01-01T00:00:01Z one",
            "2024-01-01T00:00:02Z two",
            "2024-01-01T00:00:03Z three",
        ];
        let q = LogQuery {
            until: Some("2024-01-01T00:00:02Z".parse().unwrap()),
            ..q()
        };
        let r = go(&input, &q).await;
        assert_eq!(r.lines, ["one", "two"]);
        assert!(r.capped_at.is_none());

        let q = LogQuery { max_fetch: 1, ..q };
        let r = go(&input, &q).await;
        assert_eq!(r.capped_at.as_deref(), Some("2024-01-01T00:00:01Z"));
    }

    #[tokio::test]
    async fn tail_keeps_newest() {
        let q = LogQuery { tail: 2, ..q() };
        assert_eq!(go(&["1", "2", "3"], &q).await.lines, ["2", "3"]);
    }

    #[test]
    fn times() {
        let now: Timestamp = "2024-01-01T01:00:00Z".parse().unwrap();
        assert_eq!(
            parse_time("15m", now).unwrap().to_string(),
            "2024-01-01T00:45:00Z"
        );
        assert_eq!(
            parse_time("2023-12-31T00:00:00Z", now).unwrap().to_string(),
            "2023-12-31T00:00:00Z"
        );
        assert!(parse_time("5x", now).is_err());
        assert!(parse_time("-5m", now).is_err());
    }
}

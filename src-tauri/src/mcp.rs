//! Built-in MCP server: Streamable HTTP (plain JSON responses) on 127.0.0.1, bearer-token auth, read-only.
//! Each cluster exposes only what Settings → Clusters → MCP access allows, re-read on every call.
//! Every tool call is recorded in an in-memory access log shown in Settings.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Event, Pod};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams, LogParams};
use regex::RegexBuilder;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::kube_ops::{self, ResourceInfo};
use crate::log_query::{self, LogQuery, LogResult};
use crate::settings::McpAccess;
use crate::state::{err, kerr, AppState, Result};
use crate::strings;

const MAX_ROWS: usize = 500;
const LOG_SIZE: usize = 500;
/// Pods read per get_logs call on a deployment.
const MAX_LOG_PODS: usize = 10;

#[derive(Default)]
pub struct McpServer {
    stop: Mutex<Option<CancellationToken>>,
    /// None = stopped; Some(Ok(url)) running; Some(Err) failed to start.
    status: Mutex<Option<std::result::Result<String, String>>>,
    log: Mutex<VecDeque<AccessEntry>>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccessEntry {
    time_ms: u64,
    tool: String,
    cluster: String,
    target: String,
    /// "ok" | "denied" | "error"
    outcome: String,
    detail: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    running: bool,
    url: Option<String>,
    error: Option<String>,
}

/// Why a call failed: the user's rules said no, or the cluster did.
enum Fail {
    Denied(String),
    Error(String),
}

impl From<String> for Fail {
    fn from(e: String) -> Self {
        Fail::Error(e)
    }
}

type ToolResult = std::result::Result<(String, String), Fail>; // (text for the model, detail for the log)

/// Stop the server (if any) and start it again when enabled in settings.
pub fn restart(app: &AppHandle) {
    let srv = app.state::<McpServer>();
    if let Some(t) = srv.stop.lock().unwrap().take() {
        t.cancel();
    }
    let (enabled, port, token) = {
        let st = app.state::<AppState>();
        let mut s = st.settings.lock().unwrap();
        if s.mcp_enabled && s.mcp_token.is_none() {
            s.mcp_token = Some(uuid::Uuid::new_v4().simple().to_string());
            let _ = crate::settings::save(&s);
        }
        (
            s.mcp_enabled,
            s.mcp_port,
            s.mcp_token.clone().unwrap_or_default(),
        )
    };
    if !enabled {
        *srv.status.lock().unwrap() = None;
        let _ = app.emit("mcp-status", ());
        return;
    }
    let cancel = CancellationToken::new();
    *srv.stop.lock().unwrap() = Some(cancel.clone());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // The previous listener may still be releasing the port.
        let mut bound = Err(std::io::Error::other("unbound"));
        for _ in 0..10 {
            bound = TcpListener::bind(("127.0.0.1", port)).await;
            if bound.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let srv = app.state::<McpServer>();
        let listener = match bound {
            Ok(l) => l,
            Err(e) => {
                *srv.status.lock().unwrap() = Some(Err(strings::cannot_listen(port, e)));
                let _ = app.emit("mcp-status", ());
                return;
            }
        };
        *srv.status.lock().unwrap() = Some(Ok(format!("http://127.0.0.1:{port}/mcp")));
        let _ = app.emit("mcp-status", ());
        loop {
            let stream = tokio::select! {
                _ = cancel.cancelled() => break,
                r = listener.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
            };
            let (app, token, cancel) = (app.clone(), token.clone(), cancel.clone());
            tokio::spawn(async move {
                let svc =
                    hyper::service::service_fn(move |req| handle(app.clone(), token.clone(), req));
                let conn = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc);
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = conn => {}
                }
            });
        }
    });
}

fn reply(code: StatusCode, body: Value) -> Response<Full<Bytes>> {
    let bytes = if body.is_null() {
        vec![]
    } else {
        serde_json::to_vec(&body).unwrap_or_default()
    };
    Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .unwrap()
}

async fn handle(
    app: AppHandle,
    token: String,
    req: Request<Incoming>,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    // DNS-rebinding guard (the spec requires Origin validation); non-browser clients send no Origin.
    if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
        let local = ["http://localhost", "http://127.0.0.1"]
            .iter()
            .any(|p| origin == *p || origin.starts_with(&format!("{p}:")));
        if !local {
            return Ok(reply(StatusCode::FORBIDDEN, Value::Null));
        }
    }
    // ponytail: plain string compare; constant-time compare if this ever listens beyond loopback.
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {token}")) {
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            json!({"error": "missing or wrong bearer token"}),
        ));
    }
    if req.uri().path() != "/mcp" {
        return Ok(reply(StatusCode::NOT_FOUND, Value::Null));
    }
    // No server-initiated streams: GET (SSE) and DELETE (sessions) aren't offered.
    if req.method() != Method::POST {
        return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, Value::Null));
    }
    let Ok(body) = req.into_body().collect().await else {
        return Ok(reply(StatusCode::BAD_REQUEST, Value::Null));
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body.to_bytes()) else {
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}),
        ));
    };
    // Notifications and responses carry no id.
    let Some(id) = msg.get("id").cloned() else {
        return Ok(reply(StatusCode::ACCEPTED, Value::Null));
    };
    let out = match rpc(
        &app,
        msg["method"].as_str().unwrap_or_default(),
        &msg["params"],
    )
    .await
    {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    };
    Ok(reply(StatusCode::OK, out))
}

async fn rpc(
    app: &AppHandle,
    method: &str,
    params: &Value,
) -> std::result::Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = if ["2025-06-18", "2025-03-26", "2024-11-05"].contains(&asked) {
                asked
            } else {
                "2025-06-18"
            };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "kube-portal", "version": app.package_info().version.to_string()},
                "instructions": "Read-only access to the Kubernetes clusters the user shared from Kube Portal. Start with list_clusters to see which clusters, resource types and data are allowed.",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let off = disabled_tools(app);
            let max_lines = max_log_lines(app);
            let mut list = tools(max_lines);
            if let Some(a) = list.as_array_mut() {
                a.retain(|t| !off.iter().any(|n| t["name"] == n.as_str()));
            }
            Ok(json!({"tools": list}))
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let args = &params["arguments"];
            let res = if disabled_tools(app).iter().any(|n| n == name) {
                Err(Fail::Denied(format!(
                    "tool \"{name}\" is turned off in Kube Portal"
                )))
            } else {
                call_tool(app, name, args).await
            };
            let cluster = args["cluster"].as_str().unwrap_or_default().to_string();
            let target = describe(name, args);
            let (outcome, detail, text, is_error) = match res {
                Ok((text, detail)) => ("ok", detail, text, false),
                Err(Fail::Denied(m)) => ("denied", m.clone(), m, true),
                Err(Fail::Error(m)) => ("error", m.clone(), m, true),
            };
            record(
                app,
                AccessEntry {
                    time_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                    tool: name.to_string(),
                    cluster,
                    target,
                    outcome: outcome.into(),
                    detail,
                },
            );
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    }
}

fn disabled_tools(app: &AppHandle) -> Vec<String> {
    app.state::<AppState>()
        .settings
        .lock()
        .unwrap()
        .mcp_disabled_tools
        .clone()
}

fn record(app: &AppHandle, entry: AccessEntry) {
    let srv = app.state::<McpServer>();
    let mut log = srv.log.lock().unwrap();
    if log.len() == LOG_SIZE {
        log.pop_front();
    }
    log.push_back(entry.clone());
    let _ = app.emit("mcp-access", entry);
}

/// Short "what was asked for" for the access log.
fn describe(tool: &str, a: &Value) -> String {
    let s = |k: &str| a[k].as_str().unwrap_or_default();
    let ns = |k: &str| {
        if s(k).is_empty() {
            String::new()
        } else {
            format!(" in {}", s(k))
        }
    };
    match tool {
        "list_resources" => format!(
            "{}{}{}",
            s("resource"),
            ns("namespace"),
            if s("labelSelector").is_empty() {
                String::new()
            } else {
                format!(" [{}]", s("labelSelector"))
            }
        ),
        "get_resource" => format!("{}/{}{}", s("resource"), s("name"), ns("namespace")),
        "get_deployment" => format!("deployments.apps/{}{}", s("name"), ns("namespace")),
        "get_logs" => {
            let mut t = format!(
                "{}{}{}",
                if s("deployment").is_empty() {
                    format!("pod/{}", s("pod"))
                } else {
                    format!("deployment/{}", s("deployment"))
                },
                if s("container").is_empty() {
                    String::new()
                } else {
                    format!(" ({})", s("container"))
                },
                ns("namespace")
            );
            for k in ["since", "until", "grep"] {
                if !s(k).is_empty() {
                    t.push_str(&format!(" {k}={}", s(k)));
                }
            }
            t
        }
        "list_events" => format!(
            "events{}{}",
            if s("name").is_empty() {
                String::new()
            } else {
                format!(" for {}", s("name"))
            },
            ns("namespace")
        ),
        _ => String::new(),
    }
}

fn tools(max_lines: usize) -> Value {
    let cluster = json!({"type": "string", "description": "Cluster id from list_clusters"});
    let ns =
        json!({"type": "string", "description": "Namespace; omit for every allowed namespace"});
    json!([
        {
            "name": "list_clusters",
            "description": "Clusters shared with you, and per cluster the allowed resource types, namespaces and data (objects / logs / events).",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "list_resources",
            "description": "kubectl-style table (the columns `kubectl get` shows) of one allowed resource type.",
            "inputSchema": {"type": "object", "required": ["cluster", "resource"], "properties": {
                "cluster": cluster, "namespace": ns,
                "resource": {"type": "string", "description": "Resource type id from list_clusters, e.g. pods or deployments.apps"},
                "labelSelector": {"type": "string"},
            }},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "get_resource",
            "description": "Full manifest (YAML) of one object. Only where the cluster allows objects; Secret values are always redacted.",
            "inputSchema": {"type": "object", "required": ["cluster", "resource", "name"], "properties": {
                "cluster": cluster, "resource": {"type": "string"}, "name": {"type": "string"},
                "namespace": {"type": "string", "description": "Required for namespaced resources"},
            }},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "get_deployment",
            "description": "Status of one deployment: replicas, containers and images, conditions, and its pods if pods are shared. Only where deployments.apps is shared.",
            "inputSchema": {"type": "object", "required": ["cluster", "namespace", "name"], "properties": {
                "cluster": cluster, "namespace": {"type": "string"}, "name": {"type": "string"},
            }},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "get_logs",
            "description": format!("Log lines of a pod, or of every pod of a deployment (each line prefixed with its pod). Give pod or deployment. Reads the most recent tailLines lines of the since..until window, then keeps those matching grep. At most {max_lines} lines are read per pod. Only where the cluster allows logs."),
            "inputSchema": {"type": "object", "required": ["cluster", "namespace"], "properties": {
                "cluster": cluster, "namespace": {"type": "string"}, "pod": {"type": "string"},
                "deployment": {"type": "string", "description": format!("Deployment name; logs of up to {MAX_LOG_PODS} of its pods")},
                "container": {"type": "string", "description": "Defaults to the pod's default container"},
                "tailLines": {"type": "integer", "description": format!("Most recent lines of the window to read, per pod. Default 200 ({max_lines} with grep), max {max_lines}")},
                "since": {"type": "string", "description": "Start of the window: a duration ago (30s, 15m, 2h, 1d) or an RFC 3339 time"},
                "until": {"type": "string", "description": "End of the window, same formats as since. Reads forward from since, so keep the window short"},
                "grep": {"type": "string", "description": "Regular expression (Rust regex syntax); only matching lines are returned"},
                "ignoreCase": {"type": "boolean"},
                "context": {"type": "integer", "description": "Lines shown around each grep match, max 20"},
                "timestamps": {"type": "boolean", "description": "Prefix each line with its RFC 3339 time"},
                "previous": {"type": "boolean", "description": "Logs of the previous (crashed) container"},
            }},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "list_events",
            "description": "Recent events, newest first, optionally for one object name. Only where the cluster allows events.",
            "inputSchema": {"type": "object", "required": ["cluster"], "properties": {
                "cluster": cluster, "namespace": ns, "name": {"type": "string", "description": "Involved object name"},
            }},
            "annotations": {"readOnlyHint": true},
        },
    ])
}

fn arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a[k].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn need<'a>(a: &'a Value, k: &str) -> std::result::Result<&'a str, Fail> {
    arg(a, k).ok_or_else(|| Fail::Error(format!("missing argument: {k}")))
}

/// Names and namespaces are pasted into API paths, so anything that could change the path is refused.
fn check_segment(k: &str, v: &str) -> std::result::Result<(), Fail> {
    if v == "."
        || v == ".."
        || v.chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '%' | '\\') || c.is_control())
    {
        return Err(Fail::Denied(format!("invalid {k}: \"{v}\"")));
    }
    Ok(())
}

fn need_segment<'a>(a: &'a Value, k: &str) -> std::result::Result<&'a str, Fail> {
    let v = need(a, k)?;
    check_segment(k, v)?;
    Ok(v)
}

/// Hides Secret values, including the copy kubectl keeps in the last-applied annotation.
fn redact_secret(v: &mut Value) {
    for key in ["data", "stringData"] {
        if let Some(m) = v.get_mut(key).and_then(Value::as_object_mut) {
            m.values_mut().for_each(|x| *x = json!("<redacted>"));
        }
    }
    if let Some(ann) = v
        .pointer_mut("/metadata/annotations")
        .and_then(Value::as_object_mut)
    {
        if let Some(x) = ann.get_mut("kubectl.kubernetes.io/last-applied-configuration") {
            *x = json!("<redacted>");
        }
    }
}

/// Resource type id as users write it in settings: `pods`, `deployments.apps`.
pub fn resource_id(r: &ResourceInfo) -> String {
    if r.group.is_empty() {
        r.plural.clone()
    } else {
        format!("{}.{}", r.plural, r.group)
    }
}

fn access(state: &AppState, cluster: &str) -> std::result::Result<McpAccess, Fail> {
    let a = state.cluster_settings(cluster).mcp;
    // Unknown clusters look the same as unshared ones.
    if !a.enabled {
        return Err(Fail::Denied(format!(
            "cluster \"{cluster}\" is not shared over MCP"
        )));
    }
    Ok(a)
}

fn check_ns(a: &McpAccess, ns: &str) -> std::result::Result<(), Fail> {
    check_segment("namespace", ns)?;
    if a.namespaces.is_empty() || a.namespaces.iter().any(|n| n == ns) {
        Ok(())
    } else {
        Err(Fail::Denied(format!("namespace \"{ns}\" is not shared")))
    }
}

/// Namespaces to query: the one asked for (if allowed), else all (None) or each allowed one.
fn target_namespaces(
    a: &McpAccess,
    asked: Option<&str>,
) -> std::result::Result<Vec<Option<String>>, Fail> {
    match asked {
        Some(ns) => check_ns(a, ns).map(|_| vec![Some(ns.to_string())]),
        None if a.namespaces.is_empty() => Ok(vec![None]),
        None => Ok(a.namespaces.iter().cloned().map(Some).collect()),
    }
}

async fn resolve(
    state: &AppState,
    cluster: &str,
    a: &McpAccess,
    id: &str,
) -> std::result::Result<ResourceInfo, Fail> {
    if !a.resources.iter().any(|r| r == id) {
        return Err(Fail::Denied(format!(
            "resource type \"{id}\" is not shared on this cluster"
        )));
    }
    let all = kube_ops::discover_resources(state, cluster, false).await?;
    all.iter()
        .find(|r| resource_id(r) == id)
        .cloned()
        .ok_or_else(|| Fail::Error(format!("the cluster has no resource type \"{id}\"")))
}

/// Label selector string for a deployment's pods.
fn deployment_selector(d: &Deployment) -> std::result::Result<String, Fail> {
    let sel = d.spec.as_ref().map(|s| &s.selector);
    let mut parts: Vec<String> = sel
        .and_then(|s| s.match_labels.as_ref())
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    for e in sel
        .and_then(|s| s.match_expressions.as_ref())
        .into_iter()
        .flatten()
    {
        let values = e.values.clone().unwrap_or_default().join(",");
        parts.push(match e.operator.as_str() {
            "In" => format!("{} in ({values})", e.key),
            "NotIn" => format!("{} notin ({values})", e.key),
            "Exists" => e.key.clone(),
            _ => format!("!{}", e.key),
        });
    }
    if parts.is_empty() {
        return Err(Fail::Error("deployment has no pod selector".into()));
    }
    Ok(parts.join(","))
}

fn max_log_lines(app: &AppHandle) -> usize {
    let s = app.state::<AppState>();
    let n = s.settings.lock().unwrap().mcp_max_log_lines;
    n.clamp(1, 100_000) as usize
}

async fn query_logs(
    pods: &Api<Pod>,
    name: &str,
    lp: &LogParams,
    q: &LogQuery,
) -> Result<LogResult> {
    let reader = pods.log_stream(name, lp).await.map_err(kerr)?;
    log_query::run(crate::streams::lossy_lines(reader), q)
        .await
        .map_err(err)
}

fn render_logs(r: &LogResult, prefix: &str, out: &mut String) {
    for l in &r.lines {
        out.push_str(&format!("{prefix}{l}\n"));
    }
    if r.matched == Some(0) {
        out.push_str(&format!(
            "{prefix}<no lines matched in {} line(s) read>\n",
            r.fetched
        ));
    }
    if let Some(at) = &r.capped_at {
        out.push_str(&format!(
            "{prefix}<stopped at the {} line limit (last line read at {at}) before reaching until; move since later to see the rest>\n",
            r.fetched
        ));
    }
}

fn log_detail(r: &LogResult) -> String {
    match r.matched {
        Some(m) => format!("{m} match(es) in {} line(s)", r.fetched),
        None => format!("{} line(s)", r.lines.len()),
    }
}

fn default_container(p: &Pod) -> Option<String> {
    let ann = p
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get("kubectl.kubernetes.io/default-container"))
        .cloned();
    ann.or_else(|| p.spec.as_ref()?.containers.first().map(|c| c.name.clone()))
}

/// Status without env vars or volumes, which may hold credentials.
fn deployment_summary(d: &Deployment) -> Value {
    let spec = d.spec.as_ref();
    let st = d.status.as_ref();
    let containers: Vec<Value> = spec
        .and_then(|s| s.template.spec.as_ref())
        .map(|p| p.containers.iter().map(|c| json!({"name": c.name, "image": c.image, "ports": c.ports, "resources": c.resources})).collect())
        .unwrap_or_default();
    let conditions: Vec<Value> = st
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .map(|c| json!({"type": c.type_, "status": c.status, "reason": c.reason, "message": c.message}))
        .collect();
    json!({
        "name": d.metadata.name,
        "namespace": d.metadata.namespace,
        "revision": d.metadata.annotations.as_ref().and_then(|a| a.get("deployment.kubernetes.io/revision")),
        "replicas": {
            "desired": spec.and_then(|s| s.replicas).unwrap_or(1),
            "ready": st.and_then(|s| s.ready_replicas).unwrap_or(0),
            "updated": st.and_then(|s| s.updated_replicas).unwrap_or(0),
            "available": st.and_then(|s| s.available_replicas).unwrap_or(0),
            "unavailable": st.and_then(|s| s.unavailable_replicas).unwrap_or(0),
        },
        "strategy": spec.and_then(|s| s.strategy.as_ref()).and_then(|s| s.type_.clone()),
        "paused": spec.and_then(|s| s.paused).unwrap_or(false),
        "containers": containers,
        "conditions": conditions,
    })
}

fn pod_summary(p: &Pod) -> Value {
    let statuses = p
        .status
        .as_ref()
        .and_then(|s| s.container_statuses.clone())
        .unwrap_or_default();
    json!({
        "name": p.metadata.name,
        "phase": p.status.as_ref().and_then(|s| s.phase.clone()),
        "ready": format!("{}/{}", statuses.iter().filter(|c| c.ready).count(), statuses.len()),
        "restarts": statuses.iter().map(|c| c.restart_count).sum::<i32>(),
        "node": p.spec.as_ref().and_then(|s| s.node_name.clone()),
        "started": p.status.as_ref().and_then(|s| s.start_time.as_ref()).map(|t| t.0.to_string()),
    })
}

async fn call_tool(app: &AppHandle, name: &str, a: &Value) -> ToolResult {
    let state = app.state::<AppState>();
    let state: &AppState = &state;
    match name {
        "list_clusters" => {
            let clusters = state.settings.lock().unwrap().clusters.clone();
            let shared: Vec<Value> = clusters
                .iter()
                .filter(|(_, c)| c.mcp.enabled)
                .map(|(id, c)| json!({
                    "cluster": id,
                    "name": c.display_name.clone().unwrap_or_else(|| id.clone()),
                    "resources": c.mcp.resources,
                    "namespaces": if c.mcp.namespaces.is_empty() { json!("all") } else { json!(c.mcp.namespaces) },
                    "objects": c.mcp.objects,
                    "logs": c.mcp.logs,
                    "events": c.mcp.events,
                }))
                .collect();
            let detail = format!("{} cluster(s)", shared.len());
            Ok((serde_json::to_string_pretty(&shared).map_err(err)?, detail))
        }
        "list_resources" => {
            let cluster = need(a, "cluster")?;
            let acc = access(state, cluster)?;
            let res = resolve(state, cluster, &acc, need(a, "resource")?).await?;
            let targets = if res.namespaced {
                target_namespaces(&acc, arg(a, "namespace"))?
            } else {
                vec![None]
            };
            let client = state.client(cluster).await?;
            let mut columns = Vec::new();
            let mut rows = Vec::new();
            for ns in targets {
                let mut url = format!("{}?", res.collection_url(ns.as_deref()));
                if let Some(l) = arg(a, "labelSelector") {
                    url.push_str(&format!("labelSelector={}&", kube_ops::urlencode(l)));
                }
                let (cols, r) = kube_ops::list_table(&client, &url, &res).await?;
                columns = cols;
                rows.extend(r);
            }
            let total = rows.len();
            let rows: Vec<Value> = rows
                .into_iter()
                .take(MAX_ROWS)
                .filter_map(|r| {
                    let mut v = serde_json::to_value(r).ok()?;
                    v.as_object_mut()?.remove("uid");
                    Some(v)
                })
                .collect();
            let names: Vec<Value> = columns
                .into_iter()
                .filter_map(|c| serde_json::to_value(c).ok().map(|v| v["name"].clone()))
                .collect();
            let out = json!({"columns": names, "rows": rows, "total": total, "truncated": total > MAX_ROWS});
            Ok((
                serde_json::to_string(&out).map_err(err)?,
                format!("{total} row(s)"),
            ))
        }
        "get_resource" => {
            let cluster = need(a, "cluster")?;
            let acc = access(state, cluster)?;
            if !acc.objects {
                return Err(Fail::Denied(
                    "full objects are not shared on this cluster; use list_resources".into(),
                ));
            }
            let res = resolve(state, cluster, &acc, need(a, "resource")?).await?;
            let ns = if res.namespaced {
                let ns = need(a, "namespace")?;
                check_ns(&acc, ns)?;
                Some(ns)
            } else {
                None
            };
            let client = state.client(cluster).await?;
            let obj = res
                .api(client, ns)
                .get(need_segment(a, "name")?)
                .await
                .map_err(kerr)?;
            let mut v = serde_json::to_value(obj).map_err(err)?;
            kube_ops::strip_noise(&mut v);
            if res.kind == "Secret" || v["kind"] == "Secret" {
                redact_secret(&mut v);
            }
            let yaml = serde_yaml::to_string(&v).map_err(err)?;
            let detail = format!("{} bytes", yaml.len());
            Ok((yaml, detail))
        }
        "get_logs" => {
            let cluster = need(a, "cluster")?;
            let acc = access(state, cluster)?;
            if !acc.logs {
                return Err(Fail::Denied("logs are not shared on this cluster".into()));
            }
            let ns = need(a, "namespace")?;
            check_ns(&acc, ns)?;
            let client = state.client(cluster).await?;
            let max_lines = max_log_lines(app);
            let now = Timestamp::now();
            let time = |k| arg(a, k).map(|v| log_query::parse_time(v, now)).transpose();
            let since = time("since")?;
            let until = time("until")?;
            if let (Some(s), Some(u)) = (since, until) {
                if s >= u {
                    return Err(Fail::Error("since must be before until".into()));
                }
            }
            let pattern = arg(a, "grep")
                .map(|g| {
                    RegexBuilder::new(g)
                        .case_insensitive(a["ignoreCase"].as_bool().unwrap_or(false))
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|e| Fail::Error(format!("invalid grep: {e}")))
                })
                .transpose()?;
            let tail = a["tailLines"]
                .as_i64()
                .unwrap_or(if pattern.is_some() {
                    max_lines as i64
                } else {
                    200
                })
                .clamp(1, max_lines as i64) as usize;
            let q = LogQuery {
                until,
                pattern,
                context: a["context"].as_u64().unwrap_or(0).min(20) as usize,
                tail,
                max_fetch: max_lines,
                timestamps: a["timestamps"].as_bool().unwrap_or(false),
            };
            let lp = LogParams {
                container: arg(a, "container").map(String::from),
                previous: a["previous"].as_bool().unwrap_or(false),
                since_time: since,
                // The API can only tail from the end, so with an end time read forward instead.
                tail_lines: until.is_none().then_some(tail as i64),
                timestamps: q.timestamps || until.is_some(),
                ..Default::default()
            };
            let pods: Api<Pod> = Api::namespaced(client.clone(), ns);
            let Some(dep) = arg(a, "deployment") else {
                let r = query_logs(&pods, need_segment(a, "pod")?, &lp, &q).await?;
                let mut out = String::new();
                render_logs(&r, "", &mut out);
                return Ok((out, log_detail(&r)));
            };
            check_segment("deployment", dep)?;
            let d = Api::<Deployment>::namespaced(client, ns)
                .get(dep)
                .await
                .map_err(kerr)?;
            let mut list = pods
                .list(
                    &ListParams::default()
                        .match_any()
                        .labels(&deployment_selector(&d)?),
                )
                .await
                .map_err(kerr)?
                .items;
            list.sort_by(|x, y| x.metadata.name.cmp(&y.metadata.name));
            let total = list.len();
            let reads = list.iter().take(MAX_LOG_PODS).map(|p| {
                let name = p.metadata.name.clone().unwrap_or_default();
                let lp = LogParams {
                    container: lp.container.clone().or_else(|| default_container(p)),
                    ..lp.clone()
                };
                let (pods, q) = (&pods, &q);
                async move { (query_logs(pods, &name, &lp, q).await, name) }
            });
            let mut out = String::new();
            let (mut lines, mut matched) = (0, 0);
            for (res, name) in futures::future::join_all(reads).await {
                let prefix = format!("[{name}] ");
                match res {
                    Ok(r) => {
                        lines += r.lines.len();
                        matched += r.matched.unwrap_or(0);
                        render_logs(&r, &prefix, &mut out);
                    }
                    Err(e) => out.push_str(&format!("{prefix}<could not read logs: {e}>\n")),
                }
            }
            if total > MAX_LOG_PODS {
                out.push_str(&format!(
                    "<{} more pod(s) not shown>\n",
                    total - MAX_LOG_PODS
                ));
            }
            let shown = total.min(MAX_LOG_PODS);
            let detail = if q.pattern.is_some() {
                format!("{matched} match(es) from {shown} pod(s)")
            } else {
                format!("{lines} line(s) from {shown} pod(s)")
            };
            Ok((out, detail))
        }
        "get_deployment" => {
            let cluster = need(a, "cluster")?;
            let acc = access(state, cluster)?;
            if !acc.resources.iter().any(|r| r == "deployments.apps") {
                return Err(Fail::Denied(
                    "resource type \"deployments.apps\" is not shared on this cluster".into(),
                ));
            }
            let ns = need(a, "namespace")?;
            check_ns(&acc, ns)?;
            let client = state.client(cluster).await?;
            let d = Api::<Deployment>::namespaced(client.clone(), ns)
                .get(need_segment(a, "name")?)
                .await
                .map_err(kerr)?;
            let mut out = deployment_summary(&d);
            if acc.resources.iter().any(|r| r == "pods") {
                let list = Api::<Pod>::namespaced(client, ns)
                    .list(
                        &ListParams::default()
                            .match_any()
                            .labels(&deployment_selector(&d)?),
                    )
                    .await
                    .map_err(kerr)?;
                out["pods"] = list.items.iter().map(pod_summary).collect();
            }
            Ok((
                serde_json::to_string_pretty(&out).map_err(err)?,
                out["replicas"].to_string(),
            ))
        }
        "list_events" => {
            let cluster = need(a, "cluster")?;
            let acc = access(state, cluster)?;
            if !acc.events {
                return Err(Fail::Denied("events are not shared on this cluster".into()));
            }
            let client = state.client(cluster).await?;
            let mut lp = ListParams::default().match_any();
            if let Some(n) = arg(a, "name") {
                lp = lp.fields(&format!("involvedObject.name={n}"));
            }
            let mut events = Vec::new();
            for ns in target_namespaces(&acc, arg(a, "namespace"))? {
                let api: Api<Event> = match ns.as_deref() {
                    Some(ns) => Api::namespaced(client.clone(), ns),
                    None => Api::all(client.clone()),
                };
                events.extend(api.list(&lp).await.map_err(kerr)?.items);
            }
            let when = |e: &Event| {
                e.last_timestamp
                    .as_ref()
                    .map(|t| t.0.to_string())
                    .or_else(|| e.event_time.as_ref().map(|t| t.0.to_string()))
                    .or_else(|| {
                        e.metadata
                            .creation_timestamp
                            .as_ref()
                            .map(|t| t.0.to_string())
                    })
                    .unwrap_or_default()
            };
            events.sort_by_key(|e| std::cmp::Reverse(when(e)));
            let total = events.len();
            let lines: Vec<String> = events
                .iter()
                .take(MAX_ROWS)
                .map(|e| {
                    let o = &e.involved_object;
                    format!(
                        "{} {} {} {}/{}{} x{}: {}",
                        when(e),
                        e.type_.as_deref().unwrap_or_default(),
                        e.reason.as_deref().unwrap_or_default(),
                        o.kind.as_deref().unwrap_or_default(),
                        o.name.as_deref().unwrap_or_default(),
                        o.namespace
                            .as_deref()
                            .map(|n| format!(" ({n})"))
                            .unwrap_or_default(),
                        e.count.unwrap_or(1),
                        e.message.as_deref().unwrap_or_default().trim(),
                    )
                })
                .collect();
            Ok((lines.join("\n"), format!("{total} event(s)")))
        }
        _ => Err(Fail::Error(format!("unknown tool: {name}"))),
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn mcp_status(srv: State<'_, McpServer>) -> McpStatus {
    match srv.status.lock().unwrap().clone() {
        None => McpStatus {
            running: false,
            url: None,
            error: None,
        },
        Some(Ok(url)) => McpStatus {
            running: true,
            url: Some(url),
            error: None,
        },
        Some(Err(e)) => McpStatus {
            running: false,
            url: None,
            error: Some(e),
        },
    }
}

#[tauri::command]
pub fn mcp_access_log(srv: State<'_, McpServer>) -> Vec<AccessEntry> {
    srv.log.lock().unwrap().iter().cloned().collect()
}

#[tauri::command]
pub fn mcp_clear_log(srv: State<'_, McpServer>) {
    srv.log.lock().unwrap().clear();
}

/// New token; connected clients must be reconfigured.
#[tauri::command]
pub fn mcp_regenerate_token(app: AppHandle, state: State<'_, AppState>) -> Result<String> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    {
        let mut s = state.settings.lock().unwrap();
        s.mcp_token = Some(token.clone());
        crate::settings::save(&s)?;
    }
    restart(&app);
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_rules() {
        let all = McpAccess {
            enabled: true,
            ..Default::default()
        };
        let some = McpAccess {
            enabled: true,
            namespaces: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        assert!(matches!(
            target_namespaces(&all, None).ok().as_deref(),
            Some([None])
        ));
        assert!(
            matches!(target_namespaces(&all, Some("x")).ok().as_deref(), Some([Some(n)]) if n == "x")
        );
        assert_eq!(target_namespaces(&some, None).ok().unwrap().len(), 2);
        assert!(matches!(
            target_namespaces(&some, Some("x")),
            Err(Fail::Denied(_))
        ));
        assert!(check_ns(&some, "b").is_ok());
        for bad in ["kube-system/secrets/x", "a?b", "a#b", "a%2Fb", "..", "a\\b"] {
            assert!(matches!(check_ns(&all, bad), Err(Fail::Denied(_))), "{bad}");
        }
        assert!(check_segment("name", "system:node-proxier").is_ok());
        let core = ResourceInfo {
            group: "".into(),
            version: "v1".into(),
            kind: "Pod".into(),
            plural: "pods".into(),
            namespaced: true,
            verbs: vec![],
        };
        let apps = ResourceInfo {
            group: "apps".into(),
            plural: "deployments".into(),
            ..core.clone()
        };
        assert_eq!(resource_id(&core), "pods");
        assert_eq!(resource_id(&apps), "deployments.apps");
    }

    #[test]
    fn secret_redaction() {
        let mut v = json!({
            "kind": "Secret",
            "data": {"pw": "aHVudGVyMg=="},
            "stringData": {"pw": "hunter2"},
            "metadata": {"annotations": {"kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"pw\":\"aHVudGVyMg==\"}}", "keep": "x"}}
        });
        redact_secret(&mut v);
        assert!(!v.to_string().contains("aHVudGVyMg") && !v.to_string().contains("hunter2"));
        assert_eq!(v["metadata"]["annotations"]["keep"], "x");
    }
}

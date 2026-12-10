//! infernaut-mcp — hand-rolled MCP 2025-06-18 stdio admin server.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdio and proxies tool calls to a
//! running Infernaut gateway over HTTP with a bearer key. Zero MCP deps: the
//! protocol subset is initialize / tools/list / tools/call / ping plus the
//! initialized and cancelled notifications, exactly per the 2025-06-18 spec.
//! Tool errors surface inside `tools/call` results (`isError: true`) so the
//! model can see and self-correct; only protocol-level problems (parse,
//! batching, unknown method, invalid params) are JSON-RPC errors.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Method;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2025-06-18";
const INSTRUCTIONS: &str = "Query the local Infernaut gateway for health, config, probes, models, metrics, and telemetry events.";
const DEFAULT_URL: &str = "http://127.0.0.1:4040";
const ERROR_BODY_LIMIT: usize = 2 * 1024;
const SUCCESS_BODY_LIMIT: usize = 64 * 1024;
/// SSE has no end and no server-side limit: collect events for this long,
/// then disconnect. The history burst usually arrives instantly.
const SSE_WINDOW: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Client,
    Server,
}

impl Profile {
    fn label(self) -> &'static str {
        match self {
            Profile::Client => "client",
            Profile::Server => "server",
        }
    }
}

// ---------------------------------------------------------------- tool table

struct ToolDef {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// Hidden from `tools/list` and refused under `--profile client`.
    server_only: bool,
    destructive: bool,
    idempotent: bool,
    timeout: Duration,
    schema: Value,
}

fn tool_defs() -> Vec<ToolDef> {
    let empty = || {
        json!({
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false,
        })
    };
    vec![
        ToolDef {
            name: "health",
            title: "Infernaut Gateway Health",
            description: "Report gateway health: status, provider and model counts, and whether a bad config is being served.",
            server_only: false,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "config_status",
            title: "Infernaut Config Status",
            description: "Show the applied config generation, sha256, timestamps, boot_id, and uptime.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "config_get",
            title: "Infernaut Config",
            description: "Return the live config file as raw TOML text.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "config_validate",
            title: "Infernaut Config Validate",
            description: "Dry-run config validation: parse a full config document with the boot checks and report a summary. Never writes, reloads, or touches disk; an invalid document is reported, not applied.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: json!({
                "type": "object",
                "properties": {
                    "toml": {"type": "string", "description": "The complete config document to validate."},
                },
                "required": ["toml"],
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "config_apply",
            title: "Infernaut Config Apply",
            description: "Validate and atomically apply a full config document, then reload. Validation runs before any write: an invalid document is rejected (HTTP 422) and nothing changes; the pre-write 422 is the validator.",
            server_only: true,
            destructive: true,
            idempotent: false,
            timeout: Duration::from_secs(30),
            schema: json!({
                "type": "object",
                "properties": {
                    "toml": {"type": "string", "description": "The complete new config document."},
                },
                "required": ["toml"],
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "config_reload",
            title: "Infernaut Config Reload",
            description: "Re-read and re-apply the live config file (equivalent to SIGHUP).",
            server_only: true,
            destructive: true,
            idempotent: false,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "restart_request",
            title: "Infernaut Gateway Restart",
            description: "Ask the gateway process to restart itself after draining. Requires a reason; churn-guarded by the gateway.",
            server_only: true,
            destructive: true,
            idempotent: false,
            timeout: Duration::from_secs(30),
            schema: json!({
                "type": "object",
                "properties": {
                    "reason": {"type": "string", "description": "Why the restart is needed."},
                    "force": {"type": "boolean", "description": "Bypass the needs_restart check. Default false."},
                },
                "required": ["reason"],
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "probes_list",
            title: "Infernaut Probe Jobs",
            description: "List bounded recent probe jobs.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "probes_status",
            title: "Infernaut Probe Job",
            description: "Return one probe job by id.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "description": "Probe job id, e.g. from probes_run."},
                },
                "required": ["job_id"],
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "probes_run",
            title: "Infernaut Model Probe",
            description: "Start a probe job for one model. Measures cold-start behavior and capability evidence. May cold-start the model; long-running (up to ~2 minutes).",
            server_only: true,
            destructive: true,
            idempotent: false,
            timeout: Duration::from_secs(120),
            schema: json!({
                "type": "object",
                "properties": {
                    "model": {"type": "string", "description": "Model or route id, e.g. mock/alpha."},
                },
                "required": ["model"],
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "models_list",
            title: "Infernaut Model Catalog",
            description: "List the models and routes this gateway serves.",
            server_only: false,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "metrics_summary",
            title: "Infernaut Metrics",
            description: "Process-local request metrics. Contains no prompt or response content.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: empty(),
        },
        ToolDef {
            name: "events_tail",
            title: "Infernaut Events",
            description: "Return the most recent telemetry events (metadata only, no request or response bodies).",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(30),
            schema: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "description": "How many events to return. Default 20, max 200."},
                },
                "additionalProperties": false,
            }),
        },
        ToolDef {
            name: "routing_explain",
            title: "Infernaut Routing Explain",
            description: "Explain routing for one prompt against the live catalog: classify, score, and return the decision the gateway would make for a route, with no provider inference. The RCA tool.",
            server_only: true,
            destructive: false,
            idempotent: true,
            timeout: Duration::from_secs(60),
            schema: json!({
                "type": "object",
                "properties": {
                    "route": {"type": "string", "description": "Route id, e.g. route/private/auto."},
                    "prompt": {"type": "string", "description": "The prompt to classify and score."},
                },
                "required": ["route", "prompt"],
                "additionalProperties": false,
            }),
        },
    ]
}

fn tool_list(profile: Profile) -> Vec<Value> {
    tool_defs()
        .iter()
        .filter(|def| profile == Profile::Server || !def.server_only)
        .map(|def| {
            json!({
                "name": def.name,
                "title": def.title,
                "description": def.description,
                "inputSchema": def.schema,
                "annotations": {
                    "readOnlyHint": !def.destructive,
                    "destructiveHint": def.destructive,
                    "idempotentHint": def.idempotent,
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

// ---------------------------------------------------------------- transport

#[derive(Clone)]
struct CallSpec {
    method: Method,
    url: String,
    json: Option<Value>,
    /// Raw body for `PUT /infernaut/v1/config`; mutually exclusive with `json`.
    text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CallOutcome {
    status: u16,
    body: String,
}

/// Seam between tool execution and the network: unit tests inject `Fake`.
// shortcut: the Fake variant is constructed only by tests, so it reads as dead
// code in non-test builds; upgrade to a real trait seam if a second consumer appears.
#[allow(dead_code)]
enum Transport {
    Live {
        client: reqwest::Client,
    },
    Fake {
        replies: Arc<Mutex<VecDeque<CallOutcome>>>,
        calls: Arc<Mutex<Vec<CallSpec>>>,
    },
}

impl Transport {
    async fn call(
        &self,
        spec: &CallSpec,
        key: Option<&str>,
        timeout: Duration,
    ) -> Result<CallOutcome, String> {
        match self {
            Transport::Live { client } => {
                let mut request = client
                    .request(spec.method.clone(), &spec.url)
                    .timeout(timeout);
                if let Some(key) = key {
                    request = request.bearer_auth(key);
                }
                if let Some(body) = &spec.json {
                    request = request.json(body);
                }
                if let Some(body) = &spec.text {
                    request = request
                        .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(body.clone());
                }
                let response = request
                    .send()
                    .await
                    .map_err(|error| format!("request failed: {error}"))?;
                let status = response.status().as_u16();
                let body = response
                    .text()
                    .await
                    .map_err(|error| format!("failed to read response body: {error}"))?;
                Ok(CallOutcome { status, body })
            }
            Transport::Fake { replies, calls } => {
                calls
                    .lock()
                    .expect("fake transport lock")
                    .push(spec.clone());
                replies
                    .lock()
                    .expect("fake transport lock")
                    .pop_front()
                    .ok_or_else(|| "no fake reply queued".to_string())
            }
        }
    }

    /// `GET /infernaut/v1/events` is an SSE stream, not unary: connect,
    /// collect frames until `limit` events arrive or the window expires,
    /// then disconnect.
    async fn sse_tail(
        &self,
        url: &str,
        key: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        match self {
            Transport::Live { client } => {
                let mut request = client.get(url);
                if let Some(key) = key {
                    request = request.bearer_auth(key);
                }
                let mut response = request
                    .send()
                    .await
                    .map_err(|error| format!("request failed: {error}"))?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    return Err(format!(
                        "Infernaut returned HTTP {status}: {}",
                        truncate(&body, ERROR_BODY_LIMIT)
                    ));
                }
                let mut events = Vec::new();
                let mut buffer = String::new();
                let deadline = tokio::time::Instant::now() + SSE_WINDOW;
                while events.len() < limit {
                    match tokio::time::timeout_at(deadline, response.chunk()).await {
                        Err(_elapsed) => break,
                        Ok(Ok(Some(chunk))) => {
                            buffer.push_str(&String::from_utf8_lossy(&chunk));
                            while let Some(position) = buffer.find("\n\n") {
                                let frame = buffer[..position].to_string();
                                buffer.drain(..position + 2);
                                events.extend(collect_sse_frame(&frame));
                            }
                        }
                        Ok(Ok(None)) => break,
                        Ok(Err(error)) => {
                            return Err(format!("event stream failed: {error}"));
                        }
                    }
                }
                if events.len() > limit {
                    events.drain(..events.len() - limit);
                }
                Ok(events)
            }
            Transport::Fake { replies, .. } => {
                let outcome = replies
                    .lock()
                    .expect("fake transport lock")
                    .pop_front()
                    .ok_or_else(|| "no fake reply queued".to_string())?;
                if !(200..300).contains(&outcome.status) {
                    return Err(format!(
                        "Infernaut returned HTTP {}: {}",
                        outcome.status,
                        truncate(&outcome.body, ERROR_BODY_LIMIT)
                    ));
                }
                Ok(collect_sse_events(&outcome.body, limit))
            }
        }
    }
}

fn collect_sse_frame(frame: &str) -> Vec<Value> {
    frame
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|payload| serde_json::from_str::<Value>(payload.trim()).ok())
        .collect()
}

fn collect_sse_events(text: &str, limit: usize) -> Vec<Value> {
    let mut events = Vec::new();
    for frame in text.split("\n\n") {
        events.extend(collect_sse_frame(frame));
    }
    if events.len() > limit {
        events.drain(..events.len() - limit);
    }
    events
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &text[..end])
}

// ---------------------------------------------------------------- server

struct Server {
    url: String,
    key: Option<String>,
    profile: Profile,
    transport: Transport,
}

impl Server {
    fn base_url(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn build_spec(&self, name: &str, arguments: &Map<String, Value>) -> Result<CallSpec, String> {
        let base = self.base_url();
        let text_argument = |key: &str| {
            arguments
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("{name} requires a string '{key}' argument"))
        };
        let spec = match name {
            "health" => get(&base, "/health"),
            "config_status" => get(&base, "/infernaut/v1/config/status"),
            "config_get" => get(&base, "/infernaut/v1/config"),
            "config_apply" => CallSpec {
                method: Method::PUT,
                url: format!("{base}/infernaut/v1/config"),
                json: None,
                text: Some(text_argument("toml")?),
            },
            "config_validate" => CallSpec {
                method: Method::POST,
                url: format!("{base}/infernaut/v1/config/validate"),
                json: None,
                text: Some(text_argument("toml")?),
            },
            "config_reload" => CallSpec {
                method: Method::POST,
                url: format!("{base}/infernaut/v1/config/reload"),
                json: None,
                text: None,
            },
            "restart_request" => {
                let reason = text_argument("reason")?;
                let force = arguments
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                CallSpec {
                    method: Method::POST,
                    url: format!("{base}/infernaut/v1/restart"),
                    json: Some(json!({"reason": reason, "force": force})),
                    text: None,
                }
            }
            "probes_list" => get(&base, "/infernaut/v1/probes"),
            "probes_status" => get(
                &base,
                &format!("/infernaut/v1/probes/{}", text_argument("job_id")?),
            ),
            "probes_run" => CallSpec {
                method: Method::POST,
                url: format!("{base}/infernaut/v1/probes"),
                json: Some(json!({"model": text_argument("model")?})),
                text: None,
            },
            "models_list" => get(&base, "/v1/models"),
            "metrics_summary" => get(&base, "/infernaut/v1/metrics"),
            "routing_explain" => CallSpec {
                method: Method::POST,
                url: format!("{base}/infernaut/v1/routing/explain"),
                json: Some(json!({
                    "route": text_argument("route")?,
                    "prompt": text_argument("prompt")?,
                })),
                text: None,
            },
            other => return Err(format!("Unknown tool: {other}")),
        };
        Ok(spec)
    }

    async fn call_tool(&self, name: &str, arguments: &Map<String, Value>) -> Result<Value, String> {
        let Some(def) = tool_defs().into_iter().find(|def| def.name == name) else {
            return Err(format!("Unknown tool: {name}"));
        };
        if def.server_only && self.profile == Profile::Client {
            return Ok(tool_result(
                format!(
                    "{name} is not available with --profile client; the tool requires the server profile."
                ),
                true,
            ));
        }
        if self.key.is_none() {
            return Ok(tool_result(
                format!("{name} failed: no Infernaut key. Pass --key or set INFERNAUT_MCP_KEY."),
                true,
            ));
        }
        let outcome = if name == "events_tail" {
            let limit = arguments
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 200) as usize;
            let url = format!("{}/infernaut/v1/events", self.base_url());
            self.transport
                .sse_tail(&url, self.key.as_deref(), limit)
                .await
                .map(|events| CallOutcome {
                    status: 200,
                    body: serde_json::to_string(&json!({"events": events}))
                        .expect("serialize events"),
                })
        } else {
            let spec = self.build_spec(name, arguments)?;
            self.transport
                .call(&spec, self.key.as_deref(), def.timeout)
                .await
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => return Ok(tool_result(format!("{name} failed: {error}"), true)),
        };
        if !(200..300).contains(&outcome.status) {
            return Ok(tool_result(
                format!(
                    "{name} failed: Infernaut returned HTTP {}: {}",
                    outcome.status,
                    truncate(&outcome.body, ERROR_BODY_LIMIT)
                ),
                true,
            ));
        }
        Ok(tool_result(
            truncate(&outcome.body, SUCCESS_BODY_LIMIT),
            false,
        ))
    }
}

fn get(base: &str, path: &str) -> CallSpec {
    CallSpec {
        method: Method::GET,
        url: format!("{base}{path}"),
        json: None,
        text: None,
    }
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

// ---------------------------------------------------------------- protocol

struct ParsedRequest {
    raw: Value,
    is_request: bool,
}

fn parse_request_line(line: &str) -> Result<ParsedRequest, Value> {
    let value: Value = serde_json::from_str(line)
        .map_err(|_| error_response(Value::Null, -32700, "Parse error".to_string()))?;
    if value.is_array() {
        return Err(error_response(
            Value::Null,
            -32600,
            "batching is not supported".to_string(),
        ));
    }
    let is_valid = value.get("jsonrpc") == Some(&Value::String("2.0".to_string()))
        && value.get("method").is_some_and(Value::is_string);
    let is_request = value.get("id").is_some_and(|id| !id.is_null());
    if !is_valid {
        return Err(error_response(
            Value::Null,
            -32600,
            "Invalid Request".to_string(),
        ));
    }
    Ok(ParsedRequest {
        raw: value,
        is_request,
    })
}

fn error_response(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {"tools": {}},
        "serverInfo": {
            "name": "infernaut-mcp",
            "title": "Infernaut Gateway",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

async fn dispatch(server: &Server, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        // The client's protocolVersion is ignored: we always answer 2025-06-18.
        "initialize" => initialize_result(),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tool_list(server.profile)}),
        "tools/call" => match call_tool(server, &params).await {
            Ok(result) => result,
            Err(message) => return error_response(id, -32602, message),
        },
        other => return error_response(id, -32601, format!("Method not found: {other}")),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

async fn call_tool(server: &Server, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid params: missing tool name".to_string())?;
    let arguments = match params.get("arguments") {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("Invalid params: arguments must be an object".to_string()),
    };
    let Some(def) = tool_defs().into_iter().find(|def| def.name == name) else {
        return Err(format!("Unknown tool: {name}"));
    };
    validate_arguments(&def.schema, &arguments)
        .map_err(|error| format!("Invalid params for {name}: {error}"))?;
    server.call_tool(name, &arguments).await
}

/// Servers MUST validate tool inputs; schemas are `additionalProperties: false`.
fn validate_arguments(schema: &Value, arguments: &Map<String, Value>) -> Result<(), String> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for key in arguments.keys() {
        if !properties.contains_key(key) {
            return Err(format!("unknown argument '{key}'"));
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !arguments.contains_key(name) {
                return Err(format!("missing required argument '{name}'"));
            }
        }
    }
    for (key, value) in arguments {
        let Some(expected) = properties
            .get(key)
            .and_then(|spec| spec.get("type"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let matches = match expected {
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            _ => true,
        };
        if !matches {
            return Err(format!("argument '{key}' must be of type {expected}"));
        }
    }
    Ok(())
}

async fn handle_line(server: &Server, line: &str) -> Option<Value> {
    let parsed = match parse_request_line(line) {
        Ok(parsed) => parsed,
        Err(reply) => return Some(reply),
    };
    if !parsed.is_request {
        let method = parsed
            .raw
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method == "notifications/initialized" || method == "notifications/cancelled" {
            eprintln!("infernaut-mcp: {method}");
        } else {
            eprintln!("infernaut-mcp: ignoring unknown notification '{method}'");
        }
        return None;
    }
    Some(dispatch(server, &parsed.raw).await)
}

// ---------------------------------------------------------------- arguments

struct Settings {
    url: String,
    key: Option<String>,
    profile: Profile,
}

const USAGE: &str = "usage: infernaut-mcp [--url URL] [--key KEY] [--profile client|server]
  --url     Gateway base URL (default: $INFERNAUT_URL, else http://127.0.0.1:4040)
  --key     Bearer key for tool calls (default: $INFERNAUT_MCP_KEY). Tools fail per-call without it.
  --profile client|server (default: server). client hides mutating tools.";

fn usage_exit() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn parse_settings(arguments: Vec<String>) -> Settings {
    let mut url: Option<String> = None;
    let mut key: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut index = 0;
    while index < arguments.len() {
        let value = arguments.get(index + 1).cloned();
        match arguments[index].as_str() {
            "--url" => url = Some(value.unwrap_or_else(|| usage_exit())),
            "--key" => key = Some(value.unwrap_or_else(|| usage_exit())),
            "--profile" => profile = Some(value.unwrap_or_else(|| usage_exit())),
            "--help" | "-h" => usage_exit(),
            other => {
                eprintln!("infernaut-mcp: unknown argument '{other}'");
                usage_exit();
            }
        }
        index += 2;
    }
    let profile = match profile.as_deref() {
        None | Some("server") => Profile::Server,
        Some("client") => Profile::Client,
        Some(other) => {
            eprintln!("infernaut-mcp: unknown profile '{other}'");
            usage_exit();
        }
    };
    let url = url
        .or_else(|| std::env::var("INFERNAUT_URL").ok())
        .unwrap_or_else(|| DEFAULT_URL.to_string());
    let key = key
        .or_else(|| std::env::var("INFERNAUT_MCP_KEY").ok())
        .filter(|key| !key.is_empty());
    Settings { url, key, profile }
}

// ---------------------------------------------------------------- main

#[tokio::main]
async fn main() -> Result<()> {
    let settings = parse_settings(std::env::args().skip(1).collect());
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .user_agent(format!("infernaut-mcp/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build HTTP client")?;
    let server = Arc::new(Server {
        url: settings.url,
        key: settings.key,
        profile: settings.profile,
        transport: Transport::Live { client },
    });
    eprintln!(
        "infernaut-mcp: serving on stdio (url={}, profile={}, key={})",
        server.url,
        server.profile.label(),
        if server.key.is_some() { "set" } else { "unset" },
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            let payload = format!("{line}\n");
            if stdout.write_all(payload.as_bytes()).await.is_err() || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                // One bad byte must not kill the harness connection.
                eprintln!("infernaut-mcp: unreadable stdin line: {error}");
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let server = Arc::clone(&server);
        let tx = tx.clone();
        // One task per request so a slow tool call cannot block ping/tools/list.
        // shortcut: notifications/cancelled is ignored, bounded by per-tool timeout.
        tokio::spawn(async move {
            if let Some(response) = handle_line(&server, &line).await
                && let Ok(text) = serde_json::to_string(&response)
            {
                let _ = tx.send(text).await;
            }
        });
    }
    drop(tx);
    let _ = writer.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_server(profile: Profile, key: Option<&str>, replies: Vec<(u16, &str)>) -> Arc<Server> {
        Arc::new(Server {
            url: "http://gateway.test".to_string(),
            key: key.map(str::to_string),
            profile,
            transport: Transport::Fake {
                replies: Arc::new(Mutex::new(
                    replies
                        .into_iter()
                        .map(|(status, body)| CallOutcome {
                            status,
                            body: body.to_string(),
                        })
                        .collect(),
                )),
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        })
    }

    fn request(id: Value, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    async fn call(server: &Server, name: &str, arguments: Value) -> Value {
        dispatch(
            server,
            &request(
                json!(1),
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            ),
        )
        .await
    }

    fn text_of(result: &Value) -> &str {
        result["content"][0]["text"].as_str().expect("text content")
    }

    #[tokio::test]
    async fn parse_error_is_negative_32700_with_null_id() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = handle_line(&server, "{not json").await.expect("reply");
        assert_eq!(reply["error"]["code"], -32700);
        assert!(reply["id"].is_null());
        assert_eq!(reply["jsonrpc"], "2.0");
    }

    #[tokio::test]
    async fn batched_array_is_rejected_as_invalid_request() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = handle_line(&server, r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
            .await
            .expect("reply");
        assert_eq!(reply["error"]["code"], -32600);
        assert_eq!(reply["error"]["message"], "batching is not supported");
        assert!(reply["id"].is_null());
    }

    #[tokio::test]
    async fn unknown_method_with_id_is_negative_32601() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = handle_line(
            &server,
            r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
        )
        .await
        .expect("reply");
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(reply["id"], 7);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("resources/list")
        );
    }

    #[tokio::test]
    async fn unknown_notification_gets_no_reply() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        assert!(
            handle_line(&server, r#"{"jsonrpc":"2.0","method":"some/unknown"}"#)
                .await
                .is_none()
        );
        assert!(
            handle_line(
                &server,
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"x"}}"#
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn invalid_envelope_is_negative_32600() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = handle_line(&server, r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
            .await
            .expect("reply");
        assert_eq!(reply["error"]["code"], -32600);
        assert!(reply["id"].is_null());
    }

    #[tokio::test]
    async fn initialize_answers_2025_06_18_regardless_of_client_version() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = handle_line(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        )
        .await
        .expect("reply");
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(reply["result"]["capabilities"]["tools"], json!({}));
        assert_eq!(reply["result"]["serverInfo"]["name"], "infernaut-mcp");
        assert_eq!(reply["result"]["serverInfo"]["title"], "Infernaut Gateway");
        assert_eq!(
            reply["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(
            reply["result"]["instructions"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[tokio::test]
    async fn ping_returns_empty_result() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = dispatch(&server, &request(json!(2), "ping", Value::Null)).await;
        assert_eq!(reply["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_shape_and_profile_filtering() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = dispatch(&server, &request(json!(3), "tools/list", Value::Null)).await;
        let tools = reply["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 14);
        assert!(reply["result"].get("nextCursor").is_none());
        let expected = [
            "health",
            "config_status",
            "config_get",
            "config_validate",
            "config_apply",
            "config_reload",
            "restart_request",
            "probes_list",
            "probes_status",
            "probes_run",
            "models_list",
            "metrics_summary",
            "events_tail",
            "routing_explain",
        ];
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, expected);
        for tool in tools {
            assert!(tool["title"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(tool["description"].as_str().is_some_and(|s| !s.is_empty()));
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            for hint in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(tool["annotations"][hint].is_boolean(), "missing {hint}");
            }
        }

        let client = fake_server(Profile::Client, Some("k"), vec![]);
        let reply = dispatch(&client, &request(json!(4), "tools/list", Value::Null)).await;
        let names: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["health", "models_list"]);
    }

    #[tokio::test]
    async fn destructive_annotations_match_the_mutation_set() {
        let destructive: Vec<&str> = tool_defs()
            .iter()
            .filter(|def| def.destructive)
            .map(|def| def.name)
            .collect();
        assert_eq!(
            destructive,
            [
                "config_apply",
                "config_reload",
                "restart_request",
                "probes_run"
            ]
        );
    }

    #[tokio::test]
    async fn tool_errors_map_inside_result_with_is_error() {
        let envelope = r#"{"error":{"type":"authentication_error","code":"invalid_api_key","message":"bad key"}}"#;
        let server = fake_server(Profile::Server, Some("k"), vec![(401, envelope)]);
        let result = call(&server, "config_status", json!({})).await;
        assert_eq!(result["result"]["isError"], true);
        let text = text_of(&result["result"]);
        assert!(text.contains("config_status failed"));
        assert!(text.contains("HTTP 401"));
        // The api_error envelope passes through verbatim so the LLM can self-correct.
        assert!(text.contains(envelope));
        assert!(result.get("error").is_none());
    }

    #[tokio::test]
    async fn successful_call_passes_body_through() {
        let server = fake_server(
            Profile::Server,
            Some("k"),
            vec![(200, r#"{"status":"ok","uptime_seconds":42}"#)],
        );
        let result = call(&server, "health", json!({})).await;
        assert_eq!(result["result"]["isError"], false);
        assert_eq!(
            text_of(&result["result"]),
            r#"{"status":"ok","uptime_seconds":42}"#
        );
    }

    #[tokio::test]
    async fn missing_key_fails_per_call_not_at_startup() {
        let server = fake_server(Profile::Server, None, vec![]);
        let result = call(&server, "config_status", json!({})).await;
        assert_eq!(result["result"]["isError"], true);
        assert!(text_of(&result["result"]).contains("INFERNAUT_MCP_KEY"));
    }

    #[tokio::test]
    async fn client_profile_rejects_mutation_tools_with_is_error() {
        let server = fake_server(Profile::Client, Some("k"), vec![]);
        let result = call(&server, "config_apply", json!({"toml": "[server]\n"})).await;
        assert_eq!(result["result"]["isError"], true);
        assert!(text_of(&result["result"]).contains("server profile"));
        // Reads still work under the client profile.
        let server = fake_server(Profile::Client, Some("k"), vec![(200, "{}")]);
        let result = call(&server, "models_list", json!({})).await;
        assert_eq!(result["result"]["isError"], false);
    }

    #[tokio::test]
    async fn unknown_tool_and_bad_arguments_are_protocol_errors() {
        let server = fake_server(Profile::Server, Some("k"), vec![]);
        let reply = call(&server, "no_such_tool", json!({})).await;
        assert_eq!(reply["error"]["code"], -32602);
        let reply = call(&server, "config_apply", json!({})).await;
        assert_eq!(reply["error"]["code"], -32602);
        assert!(reply["error"]["message"].as_str().unwrap().contains("toml"));
        let reply = call(&server, "config_apply", json!({"toml": "x", "extra": 1})).await;
        assert_eq!(reply["error"]["code"], -32602);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("extra")
        );
    }

    #[tokio::test]
    async fn config_apply_sends_raw_toml_body() {
        let server = fake_server(
            Profile::Server,
            Some("k"),
            vec![(200, r#"{"applied":true}"#)],
        );
        let result = call(
            &server,
            "config_apply",
            json!({"toml": "[server]\nlisten = \"127.0.0.1:4040\"\n"}),
        )
        .await;
        assert_eq!(result["result"]["isError"], false);
        let Transport::Fake { calls, .. } = &server.transport else {
            panic!("fake transport");
        };
        let recorded = calls.lock().expect("lock");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, Method::PUT);
        assert_eq!(recorded[0].url, "http://gateway.test/infernaut/v1/config");
        assert_eq!(
            recorded[0].text.as_deref(),
            Some("[server]\nlisten = \"127.0.0.1:4040\"\n")
        );
    }

    #[tokio::test]
    async fn config_validate_sends_raw_toml_body() {
        let server = fake_server(
            Profile::Server,
            Some("k"),
            vec![(200, r#"{"valid":true,"summary":{}}"#)],
        );
        let result = call(
            &server,
            "config_validate",
            json!({"toml": "[server]\nlisten = \"127.0.0.1:4040\"\n"}),
        )
        .await;
        assert_eq!(result["result"]["isError"], false);
        let Transport::Fake { calls, .. } = &server.transport else {
            panic!("fake transport");
        };
        let recorded = calls.lock().expect("lock");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, Method::POST);
        assert_eq!(
            recorded[0].url,
            "http://gateway.test/infernaut/v1/config/validate"
        );
        assert_eq!(
            recorded[0].text.as_deref(),
            Some("[server]\nlisten = \"127.0.0.1:4040\"\n")
        );
        assert!(recorded[0].json.is_none());
    }

    #[tokio::test]
    async fn routing_explain_sends_json_body() {
        let server = fake_server(
            Profile::Server,
            Some("k"),
            vec![(200, r#"{"selected_model":"mock/org/beta"}"#)],
        );
        let result = call(
            &server,
            "routing_explain",
            json!({"route": "route/private/auto", "prompt": "hello"}),
        )
        .await;
        assert_eq!(result["result"]["isError"], false);
        let Transport::Fake { calls, .. } = &server.transport else {
            panic!("fake transport");
        };
        let recorded = calls.lock().expect("lock");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, Method::POST);
        assert_eq!(
            recorded[0].url,
            "http://gateway.test/infernaut/v1/routing/explain"
        );
        assert_eq!(
            recorded[0].json,
            Some(json!({"route": "route/private/auto", "prompt": "hello"}))
        );
        assert!(recorded[0].text.is_none());
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let text = "héllo".repeat(10);
        let cut = truncate(&text, 7);
        assert!(cut.ends_with("… [truncated]"));
        assert!(cut.len() < text.len());
    }
}

//! MCP over Streamable HTTP (GQ1, owner 2026-12-11), version 2026-07-28 only: rules
//! `gate.agent-surface`, `gate.transport` and `gate.descriptions`.
//!
//! The server offers `server/discover`, `tools/list` and `tools/call`, and nothing else: no
//! sessions, no streams, no notifications, resources, prompts, instructions or logging.

use crate::http::{Body, Request, Response};
use crate::json::{self, Value};
use crate::tools::TOOLS;

/// The one protocol version served.
pub const PROTOCOL_VERSION: &str = "2026-07-28";
/// The one endpoint path.
pub const PATH: &str = "/mcp";

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

/// Runs a tool: its name is one of `TOOLS`, and the output is the object §6 gives.
pub trait Tools {
    fn call(&mut self, name: &str, arguments: &Value) -> Value;
}

fn error(status: u16, id: Value, code: i64, message: &str, data: Option<Value>) -> Response {
    let mut e = vec![
        ("code".to_owned(), Value::Number(code.to_string())),
        ("message".to_owned(), Value::str(message)),
    ];
    if let Some(d) = data {
        e.push(("data".to_owned(), d));
    }
    let body = Value::obj([
        ("jsonrpc", Value::str("2.0")),
        ("id", id),
        ("error", Value::Object(e)),
    ]);
    Response::json(status, body.to_json())
}

fn result(id: Value, result: Value) -> Response {
    let body = Value::obj([
        ("jsonrpc", Value::str("2.0")),
        ("id", id),
        ("result", result),
    ]);
    Response::json(200, body.to_json())
}

/// A JSON-RPC id the gate accepts: a string, or an integer as `gate.json` writes one, with no
/// sign, fraction or exponent.
fn valid_id(v: &Value) -> bool {
    match v {
        Value::String(_) => true,
        Value::Number(_) => v.as_integer().is_some(),
        _ => false,
    }
}

/// Answers one authenticated request (rule `gate.transport`).
pub fn respond(req: &Request, tools: &mut dyn Tools) -> Response {
    if req.path != PATH {
        return Response::empty(404);
    }
    if req.method != "POST" {
        return Response::empty(405).with_header("Allow", "POST");
    }
    let bytes = match &req.body {
        Body::Bytes(b) => b,
        Body::NoLength => return Response::empty(411),
        Body::TooLarge => return Response::empty(413),
    };
    let Ok(msg) = json::parse(bytes) else {
        return error(400, Value::Null, -32700, "Parse error", None);
    };
    if msg.as_array().is_some() {
        // A batch.
        return Response::empty(400);
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);
    let params = msg.get("params");
    let well_formed = msg.as_object().is_some()
        && msg.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && method.is_some()
        && params.is_none_or(|p| p.as_object().is_some())
        && msg
            .as_object()
            .unwrap()
            .iter()
            .all(|(k, _)| matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"));
    let id = match id {
        Some(id) if well_formed && valid_id(&id) => id,
        // A notification. This version defines none that a client sends over HTTP.
        None if well_formed => return Response::empty(400),
        id => {
            let id = id.filter(valid_id).unwrap_or(Value::Null);
            return error(400, id, -32600, "Invalid Request", None);
        }
    };
    let method = method.expect("well_formed");
    let empty = Value::Object(Vec::new());
    let params = params.unwrap_or(&empty);

    // A client of an older version opens with `initialize`. The error names the one version
    // served, as the specification's versioning page asks.
    if method == "initialize" {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .map(Value::str)
            .unwrap_or(Value::Null);
        let data = Value::obj([
            (
                "supported",
                Value::Array(vec![Value::str(PROTOCOL_VERSION)]),
            ),
            ("requested", requested),
        ]);
        return error(400, id, -32022, "Unsupported protocol version", Some(data));
    }

    // Standard headers: present, and equal to the body.
    let mismatch = |what: &str| {
        error(
            400,
            id.clone(),
            -32020,
            &format!("Header mismatch: {what}"),
            None,
        )
    };
    let header = |name: &str| req.header_str(name);
    let Ok(Some(version_header)) = header("mcp-protocol-version") else {
        return mismatch("MCP-Protocol-Version");
    };
    if header("mcp-method") != Ok(Some(method)) {
        return mismatch("Mcp-Method");
    }
    if method == "tools/call" {
        let name = params.get("name").and_then(Value::as_str);
        if name.is_none() || header("mcp-name") != Ok(name) {
            return mismatch("Mcp-Name");
        }
    }
    let meta = params.get("_meta");
    let version = meta
        .and_then(|m| m.get(VERSION_KEY))
        .and_then(Value::as_str);
    let capabilities = meta.and_then(|m| m.get(CAPABILITIES_KEY));
    let (Some(version), Some(Value::Object(_))) = (version, capabilities) else {
        return error(400, id, -32602, "Invalid params: _meta", None);
    };
    if version != version_header {
        return mismatch("MCP-Protocol-Version");
    }
    if version != PROTOCOL_VERSION {
        let data = Value::obj([
            (
                "supported",
                Value::Array(vec![Value::str(PROTOCOL_VERSION)]),
            ),
            ("requested", Value::str(version)),
        ]);
        return error(400, id, -32022, "Unsupported protocol version", Some(data));
    }

    match method {
        "server/discover" => result(id, discover()),
        "tools/list" => result(id, list()),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).expect("checked");
            if !TOOLS.iter().any(|(n, _, _)| *n == name) {
                return error(400, id, -32602, &format!("Unknown tool: {name}"), None);
            }
            let arguments = params.get("arguments").unwrap_or(&empty);
            let output = tools.call(name, arguments);
            result(id, call_result(output))
        }
        _ => error(404, id, -32601, "Method not found", None),
    }
}

/// `server/discover`'s result.
pub fn discover() -> Value {
    Value::obj([
        ("resultType", Value::str("complete")),
        (
            "supportedVersions",
            Value::Array(vec![Value::str(PROTOCOL_VERSION)]),
        ),
        ("capabilities", Value::obj([("tools", Value::obj([]))])),
        (
            "_meta",
            Value::obj([(
                "io.modelcontextprotocol/serverInfo",
                Value::obj([
                    ("name", Value::str("goodhart-gate")),
                    ("version", Value::str(env!("CARGO_PKG_VERSION"))),
                ]),
            )]),
        ),
        ("ttlMs", Value::int(0)),
        ("cacheScope", Value::str("private")),
    ])
}

/// `tools/list`'s result.
pub fn list() -> Value {
    let tools = TOOLS
        .iter()
        .map(|(name, description, schema)| {
            Value::obj([
                ("name", Value::str(*name)),
                ("description", Value::str(*description)),
                (
                    "inputSchema",
                    json::parse(schema.as_bytes()).expect("a fixed schema"),
                ),
            ])
        })
        .collect();
    Value::obj([
        ("resultType", Value::str("complete")),
        ("tools", Value::Array(tools)),
        ("ttlMs", Value::int(0)),
        ("cacheScope", Value::str("private")),
    ])
}

/// A tool's output object as a `tools/call` result (GQ11): the object as structured content,
/// and its JSON text as the one text block.
pub fn call_result(output: Value) -> Value {
    Value::obj([
        ("resultType", Value::str("complete")),
        (
            "content",
            Value::Array(vec![Value::obj([
                ("type", Value::str("text")),
                ("text", Value::str(output.to_json())),
            ])]),
        ),
        ("structuredContent", output),
        ("isError", Value::Bool(false)),
    ])
}

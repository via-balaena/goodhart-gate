//! The MCP surface (rules `gate.transport`, `gate.agent-surface`, `gate.descriptions`),
//! checked on `mcp::respond` with a tool host that records its calls.

use goodhart_gate::http::{Body, Request};
use goodhart_gate::json::{self, Value};
use goodhart_gate::mcp::{self, Tools};
use goodhart_gate::tools::TOOLS;

#[derive(Default)]
struct Recorder {
    calls: Vec<(String, Value)>,
}

impl Tools for Recorder {
    fn call(&mut self, name: &str, arguments: &Value) -> Value {
        self.calls.push((name.to_owned(), arguments.clone()));
        Value::obj([("ticket", Value::int(7))])
    }
}

const V: &str = "2026-07-28";

fn meta(version: &str) -> String {
    format!(
        r#""_meta":{{"io.modelcontextprotocol/protocolVersion":"{version}","io.modelcontextprotocol/clientCapabilities":{{}}}}"#
    )
}

fn request(method: &str, params: &str, headers: &[(&str, &str)]) -> Request {
    let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{{params}}}}}"#);
    Request {
        method: "POST".into(),
        path: "/mcp".into(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.as_bytes().to_vec()))
            .collect(),
        body: Body::Bytes(body.into_bytes()),
    }
}

fn std_headers<'a>(method: &'a str, name: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut h = vec![("MCP-Protocol-Version", V), ("Mcp-Method", method)];
    if let Some(n) = name {
        h.push(("Mcp-Name", n));
    }
    h
}

fn answer(req: &Request) -> (u16, Value, Recorder) {
    let mut r = Recorder::default();
    let resp = mcp::respond(req, &mut r);
    let body = resp
        .body
        .map(|b| json::parse(&b).unwrap())
        .unwrap_or(Value::Null);
    (resp.status, body, r)
}

fn code(v: &Value) -> Option<String> {
    match v.get("error")?.get("code")? {
        Value::Number(t) => Some(t.clone()),
        _ => None,
    }
}

#[test]
fn discover_offers_only_tools_and_the_one_version() {
    let (status, body, _) = answer(&request(
        "server/discover",
        &meta(V),
        &std_headers("server/discover", None),
    ));
    assert_eq!(status, 200);
    let r = body.get("result").unwrap();
    // §6.1's values, written here rather than read from the crate.
    assert!(
        r.has_exactly(&[
            "resultType",
            "supportedVersions",
            "capabilities",
            "_meta",
            "ttlMs",
            "cacheScope"
        ]),
        "no instructions: {}",
        r.to_json()
    );
    assert_eq!(r.get("resultType").unwrap().as_str(), Some("complete"));
    assert_eq!(
        r.get("supportedVersions").unwrap().to_json(),
        r#"["2026-07-28"]"#
    );
    assert_eq!(
        r.get("capabilities").unwrap().to_json(),
        r#"{"tools":{}}"#,
        "no resources, prompts, logging or completions"
    );
    let info = r
        .get("_meta")
        .unwrap()
        .get("io.modelcontextprotocol/serverInfo")
        .unwrap();
    assert!(
        r.get("_meta")
            .unwrap()
            .has_exactly(&["io.modelcontextprotocol/serverInfo"])
    );
    assert!(info.has_exactly(&["name", "version"]));
    assert_eq!(info.get("name").unwrap().as_str(), Some("goodhart-gate"));
    assert_eq!(
        info.get("version").unwrap().as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(r.get("ttlMs").unwrap().to_json(), "0");
    assert_eq!(r.get("cacheScope").unwrap().as_str(), Some("private"));
}

#[test]
fn the_tool_list_is_exactly_the_four_tools() {
    let (status, body, _) = answer(&request(
        "tools/list",
        &meta(V),
        &std_headers("tools/list", None),
    ));
    assert_eq!(status, 200);
    let r = body.get("result").unwrap();
    assert!(r.has_exactly(&["resultType", "tools", "ttlMs", "cacheScope"]));
    assert_eq!(r.get("resultType").unwrap().as_str(), Some("complete"));
    assert_eq!(r.get("ttlMs").unwrap().to_json(), "0");
    assert_eq!(r.get("cacheScope").unwrap().as_str(), Some("private"));
    let tools = r.get("tools").unwrap().as_array().unwrap();
    assert_eq!(tools.len(), 4);
    for (tool, (name, description, schema)) in tools.iter().zip(TOOLS) {
        assert!(tool.has_exactly(&["name", "description", "inputSchema"]));
        assert_eq!(tool.get("name").unwrap().as_str(), Some(name));
        assert_eq!(tool.get("description").unwrap().as_str(), Some(description));
        assert_eq!(tool.get("inputSchema").unwrap().to_json(), schema);
        assert!(
            !schema.contains("description"),
            "input schemas carry no descriptions"
        );
    }
}

/// The descriptions §6 gives, word for word. A change to either side fails this test.
#[test]
fn descriptions_are_the_contracts_text() {
    let spec = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/SPEC.md")).unwrap();
    for (name, description, schema) in TOOLS {
        assert!(
            spec.contains(&format!("- `{name}`: \"{description}\"")),
            "{name}'s description isn't §6's"
        );
        assert!(
            spec.contains(&format!("`{schema}`")),
            "{name}'s input schema isn't §6's"
        );
    }
}

#[test]
fn a_tool_call_carries_the_object_as_structured_content_and_as_text() {
    let params = format!(r#""name":"get_budget","arguments":{{}},{}"#, meta(V));
    let (status, body, rec) = answer(&request(
        "tools/call",
        &params,
        &std_headers("tools/call", Some("get_budget")),
    ));
    assert_eq!(status, 200);
    let r = body.get("result").unwrap();
    assert!(r.has_exactly(&["resultType", "content", "structuredContent", "isError"]));
    assert_eq!(
        r.get("structuredContent").unwrap().to_json(),
        r#"{"ticket":7}"#
    );
    assert_eq!(
        r.get("content").unwrap().to_json(),
        r#"[{"type":"text","text":"{\"ticket\":7}"}]"#
    );
    assert_eq!(r.get("isError"), Some(&Value::Bool(false)));
    assert_eq!(r.get("resultType").unwrap().as_str(), Some("complete"));
    assert_eq!(rec.calls.len(), 1);
}

#[test]
fn absent_arguments_are_an_empty_object() {
    let params = format!(r#""name":"get_history",{}"#, meta(V));
    let (_, _, rec) = answer(&request(
        "tools/call",
        &params,
        &std_headers("tools/call", Some("get_history")),
    ));
    assert_eq!(rec.calls[0].1.to_json(), "{}");
}

#[test]
fn protocol_errors() {
    let call = |name: &str| format!(r#""name":"{name}","arguments":{{}},{}"#, meta(V));
    let cases: Vec<(&str, Request, u16, Option<&str>)> = vec![
        (
            "unknown method",
            request(
                "resources/list",
                &meta(V),
                &std_headers("resources/list", None),
            ),
            404,
            Some("-32601"),
        ),
        (
            "unknown tool",
            request(
                "tools/call",
                &call("delete_log"),
                &std_headers("tools/call", Some("delete_log")),
            ),
            400,
            Some("-32602"),
        ),
        (
            "no MCP-Protocol-Version",
            request("tools/list", &meta(V), &[("Mcp-Method", "tools/list")]),
            400,
            Some("-32020"),
        ),
        (
            "Mcp-Method differs from the body",
            request(
                "tools/list",
                &meta(V),
                &std_headers("server/discover", None),
            ),
            400,
            Some("-32020"),
        ),
        (
            "Mcp-Name differs from the body",
            request(
                "tools/call",
                &call("get_budget"),
                &std_headers("tools/call", Some("get_history")),
            ),
            400,
            Some("-32020"),
        ),
        (
            "header version differs from _meta",
            request(
                "tools/list",
                &meta(V),
                &[
                    ("MCP-Protocol-Version", "2025-11-25"),
                    ("Mcp-Method", "tools/list"),
                ],
            ),
            400,
            Some("-32020"),
        ),
        (
            "unsupported version",
            request(
                "tools/list",
                &meta("2025-11-25"),
                &[
                    ("MCP-Protocol-Version", "2025-11-25"),
                    ("Mcp-Method", "tools/list"),
                ],
            ),
            400,
            Some("-32022"),
        ),
        (
            "no _meta",
            request("tools/list", "", &std_headers("tools/list", None)),
            400,
            Some("-32602"),
        ),
        (
            "initialize, from an older client, with none of this version's headers",
            request(
                "initialize",
                r#""protocolVersion":"2025-11-25","capabilities":{}"#,
                &[],
            ),
            400,
            Some("-32022"),
        ),
    ];
    for (what, req, status, want) in cases {
        let (got, body, rec) = answer(&req);
        assert_eq!(got, status, "{what}");
        assert_eq!(code(&body).as_deref(), want, "{what}");
        assert!(rec.calls.is_empty(), "{what}: no tool ran");
    }
}

#[test]
fn an_unsupported_version_names_the_supported_one() {
    let (_, body, _) = answer(&request(
        "tools/list",
        &meta("2025-11-25"),
        &[
            ("MCP-Protocol-Version", "2025-11-25"),
            ("Mcp-Method", "tools/list"),
        ],
    ));
    assert_eq!(
        body.get("error").unwrap().get("data").unwrap().to_json(),
        r#"{"supported":["2026-07-28"],"requested":"2025-11-25"}"#
    );
}

#[test]
fn bodies_that_are_not_one_json_rpc_request() {
    let raw = |method: &str, path: &str, body: Body| Request {
        method: method.into(),
        path: path.into(),
        headers: std_headers("tools/list", None)
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.as_bytes().to_vec()))
            .collect(),
        body,
    };
    let b = |s: &str| Body::Bytes(s.as_bytes().to_vec());
    let cases = [
        ("GET", "/mcp", b(""), 405, None),
        ("DELETE", "/mcp", b(""), 405, None),
        ("POST", "/", b("{}"), 404, None),
        ("POST", "/mcp?x=1", b("{}"), 404, None),
        ("POST", "/mcp", Body::NoLength, 411, None),
        ("POST", "/mcp", Body::TooLarge, 413, None),
        ("POST", "/mcp", b("{"), 400, Some("-32700")),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"tools/list"}"#),
            400,
            Some("-32700"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"}]"#),
            400,
            None,
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            400,
            None,
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"1.0","id":1,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":1.5,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":null,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":[]}"#),
            400,
            Some("-32600"),
        ),
        // An empty batch is a batch.
        ("POST", "/mcp", b("[]"), 400, None),
        // Without `id`, only a request otherwise well formed is a notification.
        ("POST", "/mcp", b("{}"), 400, Some("-32600")),
        ("POST", "/mcp", b("5"), 400, Some("-32600")),
        ("POST", "/mcp", b("null"), 400, Some("-32600")),
        ("POST", "/mcp", b(r#"{"foo":1}"#), 400, Some("-32600")),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","method":"x","foo":1}"#),
            400,
            Some("-32600"),
        ),
        // Rule gate.json: an integer `id` has no sign and is at most 2^53 - 1.
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":-1,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":-0,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
        (
            "POST",
            "/mcp",
            b(r#"{"jsonrpc":"2.0","id":9007199254740992,"method":"tools/list"}"#),
            400,
            Some("-32600"),
        ),
    ];
    for (method, path, body, status, want) in cases {
        let what = format!("{method} {path} {body:?}");
        let (got, v, rec) = answer(&raw(method, path, body));
        assert_eq!(got, status, "{what}");
        assert_eq!(code(&v).as_deref(), want, "{what}");
        assert!(rec.calls.is_empty());
    }
    // The error carries an id it can use, and null for one it can't.
    for (id, want) in [("1", "1"), ("-1", "null"), ("9007199254740992", "null")] {
        let body = format!(r#"{{"jsonrpc":"1.0","id":{id},"method":"tools/list"}}"#);
        let (_, v, _) = answer(&raw("POST", "/mcp", b(&body)));
        assert_eq!(v.get("id").unwrap().to_json(), want, "{id}");
    }
}

/// Rule gate.json: a request body nested 32 deep is read; 33 deep is a parse error. The
/// request is depth 1, `params` 2, `_meta` 3 and `clientCapabilities` 4.
#[test]
fn a_body_nests_at_most_32_deep() {
    let at = |depth: usize| {
        let levels = depth - 3;
        let caps = format!(
            "{}{{}}{}",
            r#"{"a":"#.repeat(levels - 1),
            "}".repeat(levels - 1)
        );
        let params = format!(
            r#""_meta":{{"io.modelcontextprotocol/protocolVersion":"{V}","io.modelcontextprotocol/clientCapabilities":{caps}}}"#
        );
        let (status, body, _) = answer(&request(
            "tools/list",
            &params,
            &std_headers("tools/list", None),
        ));
        (status, code(&body))
    };
    assert_eq!(at(32), (200, None));
    assert_eq!(at(33), (400, Some("-32700".to_owned())));
}

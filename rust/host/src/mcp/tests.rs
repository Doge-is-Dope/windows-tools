use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, request::Builder},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use windows_tools_core::{Execution, Lease, RpcResult, Session, Target, files::Files};

const TOKEN: &str = "a-token-of-at-least-thirty-two-characters";
const ORIGIN: &str = "https://127.0.0.1:8767";

struct Native;
impl Execution for Native {
    fn run(&self, _: serde_json::Value, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(serde_json::json!({}))
    }
}
impl Session for Native {
    fn describe(&self, target: &Target, _: bool) -> serde_json::Value {
        serde_json::json!({"target": target})
    }
}

fn adapter() -> Arc<Adapter> {
    let base = Target {
        host_instance: "instance".into(),
        control_epoch: 0,
    };
    let lease = Lease::new(std::time::Duration::from_secs(5));
    let tools = Arc::new(Toolset::new(
        base,
        lease,
        Box::new(Native),
        Box::new(Native),
    ));
    let root = std::env::temp_dir().join(format!(
        "windows-tools-http-{}",
        uuid::Uuid::new_v4().simple()
    ));
    Adapter::new(tools, ORIGIN.into(), None, Files::new(root), TOKEN)
}

fn request(method: Method, uri: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:8767")
        .header("authorization", format!("Bearer {TOKEN}"))
}

async fn send(adapter: Arc<Adapter>, request: Request<Body>) -> (StatusCode, Value) {
    let response = router(adapter).oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// A stateless (2026-07-28) request: no handshake; its version and capabilities in `_meta`.
fn listing(method_header: Option<&str>) -> Request<Body> {
    let body = json!({"jsonrpc": "2.0", "id": "1", "method": "tools/list", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }}});
    let mut builder = request(Method::POST, "/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28");
    if let Some(method) = method_header {
        builder = builder.header("mcp-method", method);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

#[test]
fn only_the_token_is_let_in() {
    let a = adapter();
    assert!(a.authenticated(TOKEN));
    assert!(!a.authenticated("another-token-of-at-least-thirty-two-chars"));
    assert!(!a.authenticated(""));
}
#[test]
fn the_tool_list_is_the_two_model_facing_tools() {
    let names: Vec<_> = catalog::TOOLS
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(names, ["windows_describe", "windows_exec_run"]);
    let schema = serde_json::to_value(&catalog::TOOLS[1].input_schema).unwrap();
    assert_eq!(schema["required"], serde_json::json!(["command"]));
}

#[tokio::test]
async fn a_stateless_request_is_answered_without_a_handshake() {
    let (status, body) = send(adapter(), listing(Some("tools/list"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["tools"][1]["name"], "windows_exec_run");
    // Without the method header, the request is refused before any handler runs.
    let (status, _) = send(adapter(), listing(None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_file_is_placed_only_under_the_lease_and_never_replaced() {
    let adapter = adapter();
    let put = |uri: &str| {
        request(Method::PUT, uri)
            .header("content-length", "5")
            .body(Body::from("bytes"))
            .unwrap()
    };
    let human = "/connector/files?folder=t1&name=report.xlsx&hostInstance=instance&controlEpoch=0";
    let (status, refused) = send(adapter.clone(), put(human)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refused["error"]["code"], "human_control");

    assert!(adapter.tools.lease.resume(0)); // the agent holds the lease, in epoch 1
    let held = human.replace("controlEpoch=0", "controlEpoch=1");
    let (_, placed) = send(adapter.clone(), put(&held)).await;
    assert_eq!(placed["result"]["written"], true, "{placed}");
    let (_, again) = send(adapter.clone(), put(&held)).await;
    assert_eq!(again["result"]["written"], false);
    assert_eq!(again["result"]["path"], placed["result"]["path"]);
    let (_, bad) = send(adapter.clone(), put(&held.replace("report.xlsx", "CON"))).await;
    assert_eq!(bad["error"]["code"], "invalid_arguments");
}

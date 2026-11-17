//! MCP wire tests against the actual HTTP service, without a model or engine.

use std::{process::Stdio, time::Duration};

use dessa::{mcp, session::SessionManager};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdout, Command},
};

const PROTOCOL: &str = "2026-07-28";

struct TestServer {
    endpoint: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server() -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let router = mcp::router(SessionManager::new(None), base_url.clone());
    TestServer {
        endpoint: format!("{base_url}/mcp"),
        task: tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    }
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

async fn modern_request(server: &TestServer, method: &str, mut params: Value) -> Response {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "dessa-tests", "version": "1" },
    });
    let mut request = client()
        .post(&server.endpoint)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL)
        .header("Mcp-Method", method);
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        request = request.header("Mcp-Name", name);
    }
    request
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn modern_http_discovers_all_session_controls_without_initializing() {
    let server = server().await;
    let response = modern_request(&server, "tools/list", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("Mcp-Session-Id"));
    let body: Value = response.json().await.unwrap();
    let tools = body["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "server_status",
            "session_close",
            "session_create",
            "session_get",
            "session_interrupt",
            "session_list",
        ]
    );

    let status: Value = modern_request(
        &server,
        "tools/call",
        json!({
            "name": "server_status", "arguments": {},
        }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(
        status["result"]["structuredContent"]["service"]["engine_configured"],
        false
    );
}

#[tokio::test]
async fn unavailable_engine_is_a_structured_tool_error() {
    let server = server().await;
    let response = modern_request(
        &server,
        "tools/call",
        json!({
            "name": "session_create", "arguments": {},
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["result"]["isError"], true);
    assert!(body["result"]["structuredContent"]["error"]["code"].is_string());
    assert!(
        body.get("error").is_none(),
        "runtime failures must not become opaque JSON-RPC errors"
    );

    let sessions: Value = modern_request(
        &server,
        "tools/call",
        json!({
            "name": "session_list", "arguments": {},
        }),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(
        sessions["result"]["structuredContent"]["sessions"],
        json!([])
    );
}

#[tokio::test]
async fn modern_http_rejects_header_body_mismatch() {
    let server = server().await;
    let response = client()
        .post(&server.endpoint)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL)
        .header("Mcp-Method", "tools/call")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": {"_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL,
                "io.modelcontextprotocol/clientCapabilities": {},
            }},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32020);
}

#[tokio::test]
async fn legacy_http_initialize_remains_supported() {
    let server = server().await;
    let response = client()
        .post(&server.endpoint)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "legacy-test", "version": "1"},
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["result"]["protocolVersion"], "2025-11-25");
    assert!(body["result"]["capabilities"]["tools"].is_object());
}

async fn read_stdio_response(stdout: &mut BufReader<ChildStdout>, id: u64) -> Value {
    // Every stdout line, including any intervening notification, must be JSON-RPC.
    for _ in 0..16 {
        let mut line = String::new();
        let bytes = tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .expect("MCP response timed out")
            .unwrap();
        assert_ne!(bytes, 0, "MCP child exited before responding");
        let message: Value =
            serde_json::from_str(&line).expect("stdout contains non-protocol output");
        assert_eq!(message["jsonrpc"], "2.0");
        if message["id"] == id {
            return message;
        }
    }
    panic!("too many messages before the requested response");
}

#[tokio::test]
async fn stdio_uses_clean_json_rpc_and_exits_on_eof() {
    let data_dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_dessa"))
        .args(["--log", "off", "--data-dir"])
        .arg(data_dir.path())
        .args([
            "mcp",
            "--transport",
            "stdio",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])
        .env_remove("DESSA_ENGINE")
        .env_remove("DESSA_TOKEN")
        .env_remove("DESSA_MANIFEST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "1"},
        },
    });
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();
    let initialized = read_stdio_response(&mut stdout, 1).await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");

    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let status = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "server_status", "arguments": {}},
    });
    stdin
        .write_all(format!("{ready}\n{status}\n").as_bytes())
        .await
        .unwrap();
    let status = read_stdio_response(&mut stdout, 2).await;
    let result = &status["result"]["structuredContent"];
    assert_eq!(result["service"]["engine_configured"], false);

    // The advertised companion endpoint must be bound to a real ephemeral port.
    let base_url = result["http_base_url"].as_str().unwrap();
    let parsed_url = reqwest::Url::parse(base_url).unwrap();
    assert!(parsed_url.port().is_some_and(|port| port != 0));
    let companion = client()
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(companion.status(), StatusCode::OK);

    drop(stdin);
    let exit = tokio::time::timeout(Duration::from_secs(7), child.wait())
        .await
        .expect("stdio child did not shut down after EOF")
        .unwrap();
    assert!(exit.success());
}

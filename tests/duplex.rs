//! Deterministic transport/lifecycle tests. The child below emits synthetic
//! samples; these tests make no claim about Dessa model inference or quality.

use std::{net::IpAddr, time::Duration};

#[cfg(unix)]
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use dessa::{
    http::{self, HttpConfig},
    session::{EngineConfig, SessionManager},
};
#[cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{net::TcpListener, task::JoinHandle};
#[cfg(unix)]
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
#[cfg(unix)]
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

struct TestServer {
    base: String,
    manager: SessionManager,
    stop: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

impl TestServer {
    async fn start(engine: Option<EngineConfig>, token: Option<String>) -> Self {
        Self::with_origins(engine, token, vec![]).await
    }

    async fn with_origins(
        engine: Option<EngineConfig>,
        token: Option<String>,
        allowed_origins: Vec<String>,
    ) -> Self {
        let listener = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let manager = SessionManager::new(engine);
        let stop = CancellationToken::new();
        let task = tokio::spawn(http::serve_listener(
            listener,
            http::router(manager.clone()),
            HttpConfig {
                host: address.ip(),
                port: address.port(),
                token,
                allowed_origins,
            },
            stop.clone(),
        ));
        Self {
            base: format!("http://{address}"),
            manager,
            stop,
            task,
        }
    }

    async fn finish(self) {
        self.manager.shutdown().await;
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(3), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[cfg(unix)]
fn fixture_engine() -> EngineConfig {
    // Output precedes any input audio; echoing later test frames exercises
    // simultaneous independent directions without requiring a model download.
    EngineConfig {
        program: "sh".into(),
        model_path: None,
        args: vec![
            "-c".into(),
            r#"
IFS= read -r start
printf '%s\n' '{"type":"ready","protocol_version":1}'
printf '%s\n' '{"type":"audio","data":"AQACAA=="}'
while IFS= read -r line; do
    case "$line" in
        *'"type":"audio"'*) printf '%s\n' "$line" ;;
        *'"type":"interrupt"'*) printf '%s\n' '{"type":"interrupted"}' ;;
        *'"type":"close"'*) exit 0 ;;
    esac
done
"#
            .into(),
        ],
    }
}

#[cfg(unix)]
async fn next_message<S>(stream: &mut S) -> Message
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn missing_model_is_a_service_error_and_health_stays_live() {
    let server = TestServer::start(None, None).await;
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let spec = client
        .get(format!("{}/openapi.json", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(spec.status(), 200);
    assert_eq!(spec.json::<Value>().await.unwrap()["openapi"], "3.1.0");
    assert_eq!(
        client
            .get(format!("{}/readyz", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
    let response = client
        .post(format!("{}/v1/sessions", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "backend_unavailable"
    );
    server.finish().await;
}

#[tokio::test]
async fn auth_origin_host_and_body_limits_apply_to_the_actual_listener() {
    let token = "transport-test-token";
    let server = TestServer::start(None, Some(token.into())).await;
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .bearer_auth(token)
            .header("Origin", "https://foreign.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .bearer_auth(token)
            .header("Host", "foreign.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .post(format!("{}/v1/sessions", server.base))
            .bearer_auth(token)
            .body(vec![0; 256 * 1024 + 1])
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    server.finish().await;
}

#[tokio::test]
async fn allowed_browser_origin_can_preflight_and_read_authenticated_responses() {
    let origin = "https://voice.example";
    let token = "browser-test-token";
    let server = TestServer::with_origins(None, Some(token.into()), vec![origin.into()]).await;
    let client = reqwest::Client::new();
    let response = client
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/v1/sessions", server.base),
        )
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "POST")
        .header(
            "Access-Control-Request-Headers",
            "authorization, content-type",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(response.headers()["Access-Control-Allow-Origin"], origin);
    assert!(
        response.headers()["Access-Control-Allow-Headers"]
            .to_str()
            .unwrap()
            .contains("Authorization")
    );
    let response = client
        .post(format!("{}/v1/sessions", server.base))
        .bearer_auth(token)
        .header("Origin", origin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["Access-Control-Allow-Origin"], origin);
    let response = client
        .get(format!("{}/healthz", server.base))
        .header("Origin", origin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["Access-Control-Allow-Origin"], origin);
    let response = client
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/v1/sessions", server.base),
        )
        .header("Origin", "https://foreign.example")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(
        response
            .headers()
            .get("Access-Control-Allow-Origin")
            .is_none()
    );
    server.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn browser_websocket_auth_is_scoped_and_never_echoes_credentials() {
    let origin = "https://voice.example";
    let token = "browser-audio-token";
    let server = TestServer::with_origins(
        Some(fixture_engine()),
        Some(token.into()),
        vec![origin.into()],
    )
    .await;
    let session = server.manager.create().await.unwrap();
    let url = format!(
        "{}{}",
        server.base.replacen("http://", "ws://", 1),
        session.audio_path
    );
    let protocols = format!("dessa.pcm.v1, dessa.auth.{}", URL_SAFE_NO_PAD.encode(token));
    let request = |protocols: &str, origin: &str| {
        let mut request = url.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
        request
            .headers_mut()
            .insert("Origin", origin.parse().unwrap());
        request
    };
    let status = |error| match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => response.status().as_u16(),
        error => panic!("unexpected websocket failure: {error}"),
    };
    let wrong = format!(
        "dessa.pcm.v1, dessa.auth.{}",
        URL_SAFE_NO_PAD.encode("wrong-token")
    );
    assert_eq!(
        status(connect_async(request(&wrong, origin)).await.unwrap_err()),
        401
    );
    assert_eq!(
        status(
            connect_async(request(&protocols, "https://foreign.example"))
                .await
                .unwrap_err()
        ),
        403
    );
    let duplicate = format!("{protocols}, dessa.auth.{}", URL_SAFE_NO_PAD.encode(token));
    assert_eq!(
        status(
            connect_async(request(&duplicate, origin))
                .await
                .unwrap_err()
        ),
        401
    );
    let mut mixed = request(&protocols, origin);
    mixed
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    assert_eq!(status(connect_async(mixed).await.unwrap_err()), 401);
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(format!("{}/healthz", server.base))
            .header("Sec-WebSocket-Protocol", &protocols)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let (mut socket, response) = connect_async(request(&protocols, origin)).await.unwrap();
    assert_eq!(response.headers()["Sec-WebSocket-Protocol"], "dessa.pcm.v1");
    assert!(
        !response
            .headers()
            .values()
            .any(|value| value.to_str().unwrap_or("").contains("dessa.auth."))
    );
    next_message(&mut socket).await;
    assert_eq!(
        next_message(&mut socket).await.into_data(),
        vec![1, 0, 2, 0]
    );
    socket.close(None).await.unwrap();
    server.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_control_is_accepted_while_engine_input_is_backpressured() {
    let engine = EngineConfig { program:"sh".into(), model_path:None,
        args:vec!["-c".into(), "read -r start; printf '%s\\n' '{\"type\":\"ready\",\"protocol_version\":1}'; exec sleep 60".into()] };
    let server = TestServer::start(Some(engine), None).await;
    let session = server.manager.create().await.unwrap();
    let url = format!(
        "{}{}",
        server.base.replacen("http://", "ws://", 1),
        session.audio_path
    );
    let (mut socket, _) = connect_async(url).await.unwrap();
    next_message(&mut socket).await;
    // Fill the engine pipe and its bounded input queue. The fixture deliberately
    // stops consuming input after readiness and is killed at test teardown.
    for _ in 0..24 {
        socket
            .send(Message::Binary(vec![0; 48_000].into()))
            .await
            .unwrap();
    }
    let client = reqwest::Client::new();
    let response = tokio::time::timeout(
        Duration::from_millis(500),
        client
            .post(format!(
                "{}/v1/sessions/{}/interrupt",
                server.base, session.id
            ))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 202);
    server.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn audio_flows_before_input_and_interrupts_without_a_turn_commit() {
    let server = TestServer::start(Some(fixture_engine()), None).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/v1/sessions", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let session: Value = response.json().await.unwrap();
    let id = session["id"].as_str().unwrap();
    let url = format!(
        "{}{}",
        server.base.replacen("http://", "ws://", 1),
        session["audio_path"].as_str().unwrap()
    );
    let (mut socket, _) = connect_async(&url).await.unwrap();
    let greeting = next_message(&mut socket).await;
    assert_eq!(
        serde_json::from_str::<Value>(greeting.to_text().unwrap()).unwrap()["type"],
        "session"
    );
    assert_eq!(
        next_message(&mut socket).await.into_data(),
        vec![1, 0, 2, 0]
    );
    let second = connect_async(&url).await.unwrap_err();
    match second {
        tokio_tungstenite::tungstenite::Error::Http(response) => assert_eq!(response.status(), 409),
        error => panic!("unexpected second connection result: {error}"),
    }
    socket
        .send(Message::Binary(vec![3, 0, 4, 0].into()))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut socket).await.into_data(),
        vec![3, 0, 4, 0]
    );
    socket
        .send(Message::Text("{\"type\":\"interrupt\"}".into()))
        .await
        .unwrap();
    let interrupted = next_message(&mut socket).await;
    assert_eq!(
        serde_json::from_str::<Value>(interrupted.to_text().unwrap()).unwrap()["type"],
        "interrupted"
    );
    assert_eq!(
        client
            .delete(format!("{}/v1/sessions/{id}", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        client
            .get(format!("{}/v1/sessions/{id}", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert!(server.manager.list().is_empty());
    server.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_pcm_closes_the_socket_and_releases_its_session() {
    let server = TestServer::start(Some(fixture_engine()), None).await;
    let session = server.manager.create().await.unwrap();
    let url = format!(
        "{}{}",
        server.base.replacen("http://", "ws://", 1),
        session.audio_path
    );
    let (mut socket, _) = connect_async(url).await.unwrap();
    next_message(&mut socket).await;
    next_message(&mut socket).await;
    socket.send(Message::Binary(vec![1].into())).await.unwrap();
    let message = next_message(&mut socket).await;
    let error: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "invalid_audio");
    drop(socket);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !server.manager.list().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn failed_handshake_and_cancelled_start_reap_the_engine() {
    let wrong_version = EngineConfig {
        program: "sh".into(),
        model_path: None,
        args: vec![
            "-c".into(),
            "read -r start; printf '%s\\n' '{\"type\":\"ready\",\"protocol_version\":999}'".into(),
        ],
    };
    let manager = SessionManager::new(Some(wrong_version));
    assert_eq!(manager.create().await.unwrap_err().code, "engine_protocol");
    manager.shutdown().await;
    assert!(manager.list().is_empty());

    let stalled = EngineConfig {
        program: "sh".into(),
        model_path: None,
        args: vec!["-c".into(), "read -r start; read -r next".into()],
    };
    let manager = SessionManager::new(Some(stalled));
    let other = manager.clone();
    let task = tokio::spawn(async move { other.create().await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.list().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !manager.list().is_empty() || manager.status().active_sessions != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(manager.status().active_sessions, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_reaps_its_temporary_engine() {
    let manager = SessionManager::new(Some(fixture_engine()));
    manager.readiness().await.unwrap();
    assert!(manager.list().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn engine_error_is_delivered_before_cancellation_closes_audio() {
    let engine = EngineConfig {
        program: "sh".into(),
        model_path: None,
        args: vec![
            "-c".into(),
            r#"read -r start; printf '%s\n' '{"type":"ready","protocol_version":1}'; read -r audio; printf '%s\n' '{"type":"error","message":"test engine failure"}'; read -r close"#.into(),
        ],
    };
    let server = TestServer::start(Some(engine), None).await;
    let session = server.manager.create().await.unwrap();
    let url = format!(
        "{}{}",
        server.base.replacen("http://", "ws://", 1),
        session.audio_path
    );
    let (mut socket, _) = connect_async(url).await.unwrap();
    next_message(&mut socket).await;
    socket
        .send(Message::Binary(vec![0, 0].into()))
        .await
        .unwrap();
    let message = next_message(&mut socket).await;
    let error: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
    assert_eq!(error["error"]["code"], "engine_error");
    assert_eq!(error["error"]["message"], "test engine failure");
    server.finish().await;
}

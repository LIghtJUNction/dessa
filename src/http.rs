//! HTTP control API and full-duplex PCM WebSocket transport.

use std::{collections::HashSet, net::IpAddr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;

use crate::session::{
    AttachedSession, EngineEvent, MAX_AUDIO_BYTES, SessionError, SessionInfo, SessionManager,
};

const MAX_REQUEST_BYTES: usize = 256 * 1024;
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub host: IpAddr,
    pub port: u16,
    pub token: Option<String>,
    pub allowed_origins: Vec<String>,
}

/// Build routes without network policy. Use `secure_router` or `serve_listener`
/// before exposing them, including when merging an MCP router.
pub fn router(manager: SessionManager) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/openapi.json", get(openapi))
        .route("/v1/status", get(status))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}", get(get_session).delete(close_session))
        .route("/v1/sessions/{id}/interrupt", post(interrupt_session))
        .route("/v1/sessions/{id}/audio", get(audio_socket))
        .fallback(not_found)
        .with_state(manager)
}

pub fn secure_router(router: Router, config: &HttpConfig) -> anyhow::Result<Router> {
    let security = Arc::new(Security::new(config)?);
    Ok(router
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(security, authorize)))
}

pub async fn serve_listener(
    listener: TcpListener,
    router: Router,
    mut config: HttpConfig,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Port zero resolves before Origin/Host policy is constructed.
    config.port = listener.local_addr()?.port();
    let router = secure_router(router, &config)?;
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await?;
    Ok(())
}

pub async fn serve(router: Router, config: HttpConfig) -> anyhow::Result<()> {
    Security::new(&config)?;
    let listener = TcpListener::bind((config.host, config.port)).await?;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        token.cancel();
    });
    serve_listener(listener, router, config, shutdown).await
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"status":"ok", "version":env!("CARGO_PKG_VERSION")}))
}

async fn openapi() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json")],
        include_str!("../docs/openapi.json"),
    )
}

async fn ready(State(manager): State<SessionManager>) -> Result<Json<serde_json::Value>, ApiError> {
    manager.readiness().await?;
    Ok(Json(
        json!({"ready":true,"engine_handshake":true,"inference_verified":false}),
    ))
}

async fn status(State(manager): State<SessionManager>) -> Json<crate::session::ServiceStatus> {
    Json(manager.status())
}

async fn list_sessions(State(manager): State<SessionManager>) -> Json<serde_json::Value> {
    Json(json!({"sessions":manager.list()}))
}

async fn create_session(
    State(manager): State<SessionManager>,
) -> Result<(StatusCode, Json<SessionInfo>), ApiError> {
    Ok((StatusCode::CREATED, Json(manager.create().await?)))
}

async fn get_session(
    State(manager): State<SessionManager>,
    Path(id): Path<String>,
) -> Result<Json<SessionInfo>, ApiError> {
    Ok(Json(manager.get(&id)?))
}

async fn close_session(
    State(manager): State<SessionManager>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    manager.close(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn interrupt_session(
    State(manager): State<SessionManager>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    manager.interrupt(&id).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn audio_socket(
    State(manager): State<SessionManager>,
    Path(id): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let session = manager.attach(&id)?;
    Ok(upgrade
        .protocols(["dessa.pcm.v1"])
        .max_message_size(MAX_AUDIO_BYTES)
        .max_frame_size(MAX_AUDIO_BYTES)
        .on_upgrade(move |socket| stream_audio(socket, session)))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ClientControl {
    Interrupt,
    Close,
}

async fn stream_audio(socket: WebSocket, mut session: AttachedSession) {
    let (mut sink, mut source) = socket.split();
    let greeting = Message::Text(
        json!({"type":"session", "session":session.info()})
            .to_string()
            .into(),
    );
    if !matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(greeting)).await,
        Ok(Ok(()))
    ) {
        return;
    }
    let input = session.input();
    let cancel = session.cancellation_token();
    let input_cancel = cancel.clone();
    // Separate socket reader/writer tasks preserve duplex operation even when
    // the engine applies backpressure to one direction.
    let mut incoming = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                _ = input_cancel.cancelled() => return Ok::<_, SessionError>(()),
                message = source.next() => message,
            };
            match message {
                Some(Ok(Message::Binary(data))) => input.audio(data.to_vec()).await?,
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientControl>(&text)
                {
                    Ok(ClientControl::Interrupt) => input.interrupt().await?,
                    Ok(ClientControl::Close) => return Ok(()),
                    Err(_) => {
                        return Err(SessionError::new(
                            "invalid_message",
                            "Text frames must be an interrupt or close control message",
                        ));
                    }
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(_)) => {
                    return Err(SessionError::new(
                        "invalid_message",
                        "Audio WebSocket disconnected or exceeded its frame limit",
                    ));
                }
            }
        }
    });
    loop {
        let message = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                while let Ok(event) = session.events.try_recv() {
                    if let EngineEvent::Error(error) = event {
                        let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(error_message(error))).await;
                        break;
                    }
                }
                break;
            },
            result = &mut incoming => {
                if let Ok(Err(error)) = result {
                    let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(error_message(error))).await;
                }
                break;
            },
            event = session.events.recv() => match event {
                Some(EngineEvent::Audio(data)) => Message::Binary(data.into()),
                Some(EngineEvent::Interrupted) => Message::Text(json!({"type":"interrupted"}).to_string().into()),
                Some(EngineEvent::Error(error)) => {
                    let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(error_message(error))).await;
                    break;
                },
                None => break,
            },
        };
        if !matches!(
            tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(message)).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
    incoming.abort();
    // A JoinHandle must not be polled again after its output was consumed.
    if !incoming.is_finished() {
        let _ = incoming.await;
    }
    let _ = tokio::time::timeout(Duration::from_millis(200), sink.send(Message::Close(None))).await;
    // Dropping `session` cancels and reaps the associated engine.
}

fn error_message(error: SessionError) -> Message {
    Message::Text(json!({"type":"error", "error":error}).to_string().into())
}

struct ApiError(SessionError);

impl From<SessionError> for ApiError {
    fn from(error: SessionError) -> Self {
        Self(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.http_status_code()).unwrap_or(StatusCode::BAD_GATEWAY);
        (status, Json(json!({"error":self.0}))).into_response()
    }
}

async fn not_found() -> Response {
    rejection(
        StatusCode::NOT_FOUND,
        "not_found",
        "HTTP endpoint does not exist",
    )
}

struct Security {
    token: Option<String>,
    origins: HashSet<String>,
    hosts: Option<HashSet<String>>,
}

impl Security {
    fn new(config: &HttpConfig) -> anyhow::Result<Self> {
        if config
            .token
            .as_ref()
            .is_some_and(|token| token.is_empty() || token.chars().any(char::is_whitespace))
        {
            anyhow::bail!("HTTP bearer token must be nonempty and contain no whitespace");
        }
        if !config.host.is_loopback() && config.token.is_none() {
            anyhow::bail!(
                "A bearer token is required when binding HTTP outside the loopback interface"
            );
        }
        let mut origins = HashSet::new();
        let mut hosts = HashSet::new();
        if config.host.is_loopback() {
            let authority = std::net::SocketAddr::new(config.host, config.port).to_string();
            hosts.insert(authority.clone());
            origins.insert(format!("http://{authority}"));
            for host in ["127.0.0.1", "[::1]", "localhost"] {
                let authority = format!("{host}:{}", config.port);
                hosts.insert(authority.clone());
                origins.insert(format!("http://{authority}"));
                if config.port == 80 {
                    hosts.insert(host.to_owned());
                    origins.insert(format!("http://{host}"));
                }
            }
        }
        for origin in &config.allowed_origins {
            let url = reqwest::Url::parse(origin)?;
            anyhow::ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/"
                    && !origin.ends_with('/'),
                "Allowed origins must be exact http(s) origins without paths or a trailing slash"
            );
            origins.insert(origin.clone());
            let authority = origin.split_once("://").expect("validated URL scheme").1;
            hosts.insert(authority.to_owned());
        }
        Ok(Self {
            token: config.token.clone(),
            origins,
            hosts: config.host.is_loopback().then_some(hosts),
        })
    }

    fn check(
        &self,
        headers: &HeaderMap,
        authenticate: bool,
        websocket: bool,
    ) -> Result<(), (StatusCode, &'static str, &'static str)> {
        if let Some(hosts) = &self.hosts {
            let host = headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok());
            if !host.is_some_and(|host| hosts.contains(host)) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "invalid_host",
                    "Host is not allowed for this loopback listener",
                ));
            }
        }
        if let Some(origin) = headers.get(header::ORIGIN)
            && (headers.get_all(header::ORIGIN).iter().count() != 1
                || !origin
                    .to_str()
                    .ok()
                    .is_some_and(|value| self.origins.contains(value)))
        {
            return Err((
                StatusCode::FORBIDDEN,
                "invalid_origin",
                "Origin is not allowed",
            ));
        }
        if let Some(expected) = &self.token
            && authenticate
        {
            let socket_token = if websocket {
                websocket_token(headers)
            } else {
                Ok(None)
            };
            let valid = match (headers.get(header::AUTHORIZATION), socket_token) {
                (Some(value), Ok(None))
                    if headers.get_all(header::AUTHORIZATION).iter().count() == 1 =>
                {
                    value
                        .to_str()
                        .ok()
                        .and_then(|value| value.strip_prefix("Bearer "))
                        .is_some_and(|value| {
                            constant_time_equal(value.as_bytes(), expected.as_bytes())
                        })
                }
                (None, Ok(Some(value))) => constant_time_equal(&value, expected.as_bytes()),
                _ => false,
            };
            if !valid {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "A valid bearer token is required",
                ));
            }
        }
        Ok(())
    }
}

fn constant_time_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

async fn authorize(
    State(security): State<Arc<Security>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .filter(|value| {
            value
                .to_str()
                .ok()
                .is_some_and(|value| security.origins.contains(value))
        })
        .cloned();
    let preflight = request.method() == Method::OPTIONS
        && request.headers().contains_key(header::ORIGIN)
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let websocket = is_audio_upgrade(&request);
    let mut response = match security.check(request.headers(), !preflight, websocket) {
        Ok(()) if preflight => preflight_response(request.headers()),
        Ok(()) => next.run(request).await,
        Err((status, code, message)) => rejection(status, code, message),
    };
    if let Some(origin) = origin {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response
            .headers_mut()
            .append(header::VARY, header::HeaderValue::from_static("Origin"));
        response.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            header::HeaderValue::from_static(
                "MCP-Session-Id, MCP-Protocol-Version, WWW-Authenticate",
            ),
        );
    }
    response
}

fn is_audio_upgrade(request: &axum::extract::Request) -> bool {
    request.method() == Method::GET
        && request
            .uri()
            .path()
            .strip_prefix("/v1/sessions/")
            .and_then(|path| path.strip_suffix("/audio"))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        && request
            .headers()
            .get(header::UPGRADE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        && request
            .headers()
            .get(header::CONNECTION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
            })
}

fn websocket_token(headers: &HeaderMap) -> Result<Option<Vec<u8>>, ()> {
    let mut token = None;
    let mut pcm_count = 0;
    for header in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        for protocol in header.to_str().map_err(|_| ())?.split(',').map(str::trim) {
            if protocol == "dessa.pcm.v1" {
                pcm_count += 1;
            }
            if let Some(encoded) = protocol.strip_prefix("dessa.auth.") {
                if token.is_some() {
                    return Err(());
                }
                token = Some(URL_SAFE_NO_PAD.decode(encoded).map_err(|_| ())?);
            }
        }
    }
    if token.is_some() && pcm_count != 1 {
        return Err(());
    }
    Ok(token)
}

fn preflight_response(headers: &HeaderMap) -> Response {
    let method = headers
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|value| value.to_str().ok());
    if !matches!(method, Some("GET" | "POST" | "DELETE" | "OPTIONS")) {
        return rejection(
            StatusCode::FORBIDDEN,
            "cors_method",
            "Requested CORS method is not supported",
        );
    }
    const ALLOWED_HEADERS: &[&str] = &[
        "authorization",
        "content-type",
        "accept",
        "mcp-protocol-version",
        "mcp-method",
        "mcp-name",
        "mcp-session-id",
        "last-event-id",
    ];
    if let Some(requested) = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        && !requested.to_str().ok().is_some_and(|value| {
            value.split(',').all(|header| {
                ALLOWED_HEADERS.contains(&header.trim().to_ascii_lowercase().as_str())
            })
        })
    {
        return rejection(
            StatusCode::FORBIDDEN,
            "cors_headers",
            "Requested CORS headers are not supported",
        );
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    response.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::HeaderValue::from_static("Authorization, Content-Type, Accept, MCP-Protocol-Version, MCP-Method, MCP-Name, MCP-Session-Id, Last-Event-ID"));
    response.headers_mut().insert(
        header::ACCESS_CONTROL_MAX_AGE,
        header::HeaderValue::from_static("600"),
    );
    response.headers_mut().append(
        header::VARY,
        header::HeaderValue::from_static(
            "Access-Control-Request-Method, Access-Control-Request-Headers",
        ),
    );
    response
}

fn rejection(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response = (
        status,
        Json(json!({"error":{"code":code,"message":message}})),
    )
        .into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HttpConfig {
        HttpConfig {
            host: "127.0.0.1".parse().unwrap(),
            port: 8080,
            token: None,
            allowed_origins: vec![],
        }
    }

    #[test]
    fn public_bind_requires_authentication() {
        let mut config = config();
        config.host = "0.0.0.0".parse().unwrap();
        assert!(Security::new(&config).is_err());
        config.token = Some("test-token".into());
        assert!(Security::new(&config).is_ok());
    }

    #[test]
    fn origin_and_host_are_checked_independently_of_authentication() {
        let security = Security::new(&config()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "localhost:8080".parse().unwrap());
        assert!(security.check(&headers, true, false).is_ok());
        headers.insert(header::ORIGIN, "https://foreign.example".parse().unwrap());
        assert_eq!(
            security.check(&headers, true, false).unwrap_err().1,
            "invalid_origin"
        );
        headers.insert(header::ORIGIN, "http://localhost:8080".parse().unwrap());
        assert!(security.check(&headers, true, false).is_ok());
        headers.insert(header::HOST, "foreign.example:8080".parse().unwrap());
        assert_eq!(
            security.check(&headers, true, false).unwrap_err().1,
            "invalid_host"
        );
    }
}

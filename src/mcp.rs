//! MCP control plane for duplex sessions.
//!
//! The official SDK owns JSON-RPC, version negotiation, stdio framing and
//! Streamable HTTP. Audio uses the accompanying HTTP service's WebSocket path;
//! it is never buffered into an MCP tool response.

use axum::Router;
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session::{SessionError, SessionInfo, SessionManager};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionId {
    /// The exact session ID returned by session_create or session_list.
    session_id: String,
}

#[derive(Clone)]
struct DessaMcp {
    sessions: SessionManager,
    base_url: String,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl DessaMcp {
    fn new(sessions: SessionManager, base_url: String) -> Self {
        Self {
            sessions,
            base_url: base_url.trim_end_matches('/').to_owned(),
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Inspect the Dessa service, engine availability and live session count. An installed model is not proof that inference is available.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    fn server_status(&self) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::structured(json!({
            "service": self.sessions.status(),
            "http_base_url": self.base_url,
            "audio_transport": "websocket",
            "official_model_page": "https://block.xyz/dessa",
        })))
    }

    #[tool(
        description = "Create a full-duplex audio session using the configured engine. Returns the session and WebSocket audio URL. Audio is PCM S16LE, mono, 24000 Hz. Send and receive audio concurrently over the WebSocket; this tool does not record microphone audio. Fails explicitly when an engine is unavailable.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn session_create(&self) -> Result<CallToolResult, ErrorData> {
        Ok(match self.sessions.create().await {
            Ok(session) => CallToolResult::structured(self.session_value(session)),
            Err(error) => tool_error(error),
        })
    }

    #[tool(
        description = "Inspect a duplex session and its WebSocket audio URL.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    fn session_get(
        &self,
        Parameters(args): Parameters<SessionId>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match self.sessions.get(&args.session_id) {
            Ok(session) => CallToolResult::structured(self.session_value(session)),
            Err(error) => tool_error(error),
        })
    }

    #[tool(
        description = "List current duplex sessions. Closed or expired sessions are not retained.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    fn session_list(&self) -> Result<CallToolResult, ErrorData> {
        let sessions: Vec<Value> = self
            .sessions
            .list()
            .into_iter()
            .map(|session| self.session_value(session))
            .collect();
        Ok(CallToolResult::structured(json!({ "sessions": sessions })))
    }

    #[tool(
        description = "Interrupt generated speech for a session while retaining the session and continuing to accept input audio. The audio client must also clear its local playback queue.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn session_interrupt(
        &self,
        Parameters(args): Parameters<SessionId>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match self.sessions.interrupt(&args.session_id).await {
            Ok(()) => CallToolResult::structured(json!({
                "session_id": args.session_id,
                "interrupted": true,
                "clear_playback_queue": true,
            })),
            Err(error) => tool_error(error),
        })
    }

    #[tool(
        description = "Close a duplex session, terminate its engine process and release its resources.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn session_close(
        &self,
        Parameters(args): Parameters<SessionId>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match self.sessions.close(&args.session_id).await {
            Ok(()) => CallToolResult::structured(json!({
                "session_id": args.session_id,
                "closed": true,
            })),
            Err(error) => tool_error(error),
        })
    }
}

impl DessaMcp {
    fn session_value(&self, session: SessionInfo) -> Value {
        let audio_url = websocket_url(&self.base_url, &session.audio_path);
        json!({ "session": session, "audio_url": audio_url })
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DessaMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_instructions(format!(
                "Dessa controls full-duplex speech sessions. First inspect server_status. \
                 Create a session, then connect an audio client to its audio_url. \
                 The HTTP audio service is {} and uses the same session manager as MCP. \
                 MCP transports carry control messages; WebSocket carries simultaneous input/output PCM audio. \
                 session_interrupt stops generated speech without closing the input stream. \
                 Close sessions when finished. Official Block Dessa weights and inference APIs \
                 have not been verified as publicly released; never present transport tests as model inference.",
                self.base_url,
            ))
    }
}

fn tool_error(error: SessionError) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "error": {
            "code": error.code,
            "message": error.message,
        }
    }))
}

fn websocket_url(base_url: &str, audio_path: &str) -> String {
    let base = base_url
        .strip_prefix("https://")
        .map(|host| format!("wss://{host}"))
        .or_else(|| {
            base_url
                .strip_prefix("http://")
                .map(|host| format!("ws://{host}"))
        });
    match base {
        Some(base) => format!("{}{audio_path}", base.trim_end_matches('/')),
        None => audio_path.to_owned(),
    }
}

/// Run the MCP stdio transport until its input closes.
///
/// The caller starts the accompanying HTTP audio listener with the same manager
/// before invoking this function. The logging subscriber must write to stderr.
pub async fn run_stdio(sessions: SessionManager, base_url: String) -> anyhow::Result<()> {
    let service = DessaMcp::new(sessions, base_url).serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Build the `/mcp` Streamable HTTP endpoint.
///
/// Merge this router into the HTTP API before applying its authentication,
/// allowed-origin validation and request-size limits.
pub fn router(sessions: SessionManager, base_url: String) -> Router {
    let service = StreamableHttpService::new(
        move || Ok(DessaMcp::new(sessions.clone(), base_url.clone())),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true),
    );
    Router::new().nest_service("/mcp", service)
}

//! Bounded full-duplex sessions for explicitly configured inference engines.
//!
//! This module defines the Dessa *toolkit* engine protocol. It does not claim
//! compatibility with an unreleased Block model or implement model inference.

use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::{
    process::Command,
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
};
use tokio_util::{
    codec::{FramedRead, FramedWrite, LinesCodec},
    sync::CancellationToken,
};

pub const PROTOCOL_VERSION: u32 = 1;
pub const SAMPLE_RATE: u32 = 24_000;
pub const CHANNELS: u8 = 1;
pub const AUDIO_FORMAT: &str = "pcm_s16le";
pub const MAX_AUDIO_BYTES: usize = 48_000;
pub const MAX_ENGINE_LINE_BYTES: usize = 96_000;
pub const MAX_SESSIONS: usize = 16;
const QUEUE_CAPACITY: usize = 8;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(60);
const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub model_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub state: String,
    pub audio_path: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub created_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ServiceStatus {
    pub engine_configured: bool,
    pub active_sessions: usize,
    pub max_sessions: usize,
    pub protocol_version: u32,
    pub upstream_model_available: bool,
}

#[derive(Clone, Debug, thiserror::Error, Serialize)]
#[error("{message}")]
pub struct SessionError {
    pub code: &'static str,
    pub message: String,
}

impl SessionError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn http_status_code(&self) -> u16 {
        match self.code {
            "backend_unavailable" | "engine_start_failed" | "engine_timeout" => 503,
            "session_not_found" => 404,
            "session_attached" | "session_closed" => 409,
            "session_limit" | "backpressure" => 429,
            "invalid_audio" | "invalid_message" => 400,
            _ => 502,
        }
    }
}

#[derive(Clone)]
pub struct SessionManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    engine: Option<EngineConfig>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    slots: Arc<Semaphore>,
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        for session in self
            .sessions
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            session.cancel.cancel();
        }
    }
}

struct Session {
    id: String,
    created_at_unix_ms: u64,
    state: Arc<AtomicU8>,
    attached: Arc<AtomicBool>,
    commands: mpsc::Sender<EngineCommand>,
    interrupt: Arc<Notify>,
    events: Mutex<Option<mpsc::Receiver<EngineEvent>>>,
    cancel: CancellationToken,
    done: watch::Receiver<bool>,
}

impl Session {
    fn info(&self) -> SessionInfo {
        let state = match self.state.load(Ordering::Acquire) {
            0 => "starting",
            1 => "ready",
            2 => "connected",
            _ => "closed",
        };
        SessionInfo {
            id: self.id.clone(),
            state: state.into(),
            audio_path: format!("/v1/sessions/{}/audio", self.id),
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            format: AUDIO_FORMAT.into(),
            created_at_unix_ms: self.created_at_unix_ms,
        }
    }
}

impl SessionManager {
    pub fn new(engine: Option<EngineConfig>) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                engine,
                sessions: Mutex::new(HashMap::new()),
                slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            }),
        }
    }

    pub fn status(&self) -> ServiceStatus {
        ServiceStatus {
            engine_configured: self.inner.engine.is_some(),
            active_sessions: MAX_SESSIONS - self.inner.slots.available_permits(),
            max_sessions: MAX_SESSIONS,
            protocol_version: PROTOCOL_VERSION,
            upstream_model_available: false,
        }
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        let mut sessions: Vec<_> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|session| session.info())
            .collect();
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        sessions
    }

    fn find(&self, id: &str) -> Result<Arc<Session>, SessionError> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| {
                SessionError::new("session_not_found", "Session does not exist or has closed")
            })
    }

    pub fn get(&self, id: &str) -> Result<SessionInfo, SessionError> {
        Ok(self.find(id)?.info())
    }

    pub async fn create(&self) -> Result<SessionInfo, SessionError> {
        let engine = self.inner.engine.clone().ok_or_else(|| SessionError::new(
            "backend_unavailable",
            "No inference engine configured. Block Dessa has no verified public model/runtime release. Configure an engine implementing the documented toolkit protocol with --engine.",
        ))?;
        let permit = self.inner.slots.clone().try_acquire_owned().map_err(|_| {
            SessionError::new("session_limit", "All inference session slots are occupied")
        })?;
        let id = uuid::Uuid::new_v4().to_string();
        let (commands, commands_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (events_tx, events) = mpsc::channel(QUEUE_CAPACITY);
        let (done_tx, done) = watch::channel(false);
        let (ready_tx, ready) = oneshot::channel();
        let cancel = CancellationToken::new();
        let mut guard = CancelOnDrop(Some(cancel.clone()));
        let state = Arc::new(AtomicU8::new(0));
        let attached = Arc::new(AtomicBool::new(false));
        let interrupt = Arc::new(Notify::new());
        let session = Arc::new(Session {
            id: id.clone(),
            created_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            state: state.clone(),
            attached: attached.clone(),
            commands,
            events: Mutex::new(Some(events)),
            cancel: cancel.clone(),
            done,
            interrupt: interrupt.clone(),
        });
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone(), session.clone());
        let manager = Arc::downgrade(&self.inner);
        tokio::spawn(run_engine(EngineTask {
            engine,
            id,
            manager,
            commands: commands_rx,
            events: events_tx,
            ready: Some(ready_tx),
            done: done_tx,
            cancel,
            state,
            attached,
            interrupt,
            _permit: permit,
        }));
        match tokio::time::timeout(STARTUP_TIMEOUT, ready).await {
            Ok(Ok(Ok(()))) => {
                guard.0 = None;
                Ok(session.info())
            }
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(SessionError::new(
                "engine_start_failed",
                "Engine stopped before its readiness handshake",
            )),
            Err(_) => Err(SessionError::new(
                "engine_timeout",
                "Engine did not become ready within 30 seconds",
            )),
        }
    }

    /// Check a real engine handshake, then reap the temporary engine process.
    pub async fn readiness(&self) -> Result<(), SessionError> {
        let info = self.create().await?;
        let session = self.find(&info.id)?;
        let _guard = CancelOnDrop(Some(session.cancel.clone()));
        self.close(&info.id).await
    }

    pub async fn interrupt(&self, id: &str) -> Result<(), SessionError> {
        let session = self.find(id)?;
        request_interrupt(&session)
    }

    pub async fn close(&self, id: &str) -> Result<(), SessionError> {
        let session = self.find(id)?;
        session.cancel.cancel();
        wait_closed(&session).await;
        Ok(())
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for session in &sessions {
            session.cancel.cancel();
        }
        for session in &sessions {
            wait_closed(session).await;
        }
    }

    pub(crate) fn attach(&self, id: &str) -> Result<AttachedSession, SessionError> {
        let session = self.find(id)?;
        if session.cancel.is_cancelled() {
            return Err(SessionError::new("session_closed", "Session has closed"));
        }
        let events = session
            .events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .ok_or_else(|| {
                SessionError::new(
                    "session_attached",
                    "A session accepts exactly one audio connection",
                )
            })?;
        session.attached.store(true, Ordering::Release);
        session.state.store(2, Ordering::Release);
        Ok(AttachedSession { session, events })
    }
}

async fn wait_closed(session: &Session) {
    let mut done = session.done.clone();
    if !*done.borrow() {
        let _ = tokio::time::timeout(IO_TIMEOUT, done.changed()).await;
    }
}

struct CancelOnDrop(Option<CancellationToken>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

pub(crate) struct AttachedSession {
    session: Arc<Session>,
    pub events: mpsc::Receiver<EngineEvent>,
}

impl AttachedSession {
    pub fn info(&self) -> SessionInfo {
        self.session.info()
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.session.cancel.clone()
    }
    pub fn input(&self) -> SessionInput {
        SessionInput(self.session.clone())
    }
}

pub(crate) struct SessionInput(Arc<Session>);

impl SessionInput {
    pub async fn audio(&self, data: Vec<u8>) -> Result<(), SessionError> {
        validate_audio(&data)?;
        send_command(&self.0, EngineCommand::Audio(data)).await
    }
    pub async fn interrupt(&self) -> Result<(), SessionError> {
        request_interrupt(&self.0)
    }
}

impl Drop for AttachedSession {
    fn drop(&mut self) {
        self.session.cancel.cancel();
    }
}

fn validate_audio(data: &[u8]) -> Result<(), SessionError> {
    if data.is_empty() || data.len() > MAX_AUDIO_BYTES || !data.len().is_multiple_of(2) {
        return Err(SessionError::new(
            "invalid_audio",
            format!(
                "PCM S16LE frames must contain an even number of bytes between 2 and {MAX_AUDIO_BYTES}"
            ),
        ));
    }
    Ok(())
}

fn request_interrupt(session: &Session) -> Result<(), SessionError> {
    if session.cancel.is_cancelled() {
        return Err(SessionError::new("session_closed", "Session has closed"));
    }
    // Interrupts have their own coalescing signal, ahead of queued input audio.
    session.interrupt.notify_one();
    Ok(())
}

async fn send_command(session: &Session, command: EngineCommand) -> Result<(), SessionError> {
    tokio::select! {
        _ = session.cancel.cancelled() => Err(SessionError::new("session_closed", "Session has closed")),
        result = tokio::time::timeout(IO_TIMEOUT, session.commands.send(command)) => match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(SessionError::new("session_closed", "Engine input stream has closed")),
            Err(_) => Err(SessionError::new("backpressure", "Engine input queue remained full for five seconds")),
        }
    }
}

enum EngineCommand {
    Audio(Vec<u8>),
    Interrupt,
}

#[derive(Debug)]
pub(crate) enum EngineEvent {
    Audio(Vec<u8>),
    Interrupted,
    Error(SessionError),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EngineMessage {
    Ready { protocol_version: u32 },
    Audio { data: String },
    Interrupted,
    Error { message: String },
}

struct EngineTask {
    engine: EngineConfig,
    id: String,
    manager: Weak<ManagerInner>,
    commands: mpsc::Receiver<EngineCommand>,
    events: mpsc::Sender<EngineEvent>,
    ready: Option<oneshot::Sender<Result<(), SessionError>>>,
    done: watch::Sender<bool>,
    cancel: CancellationToken,
    state: Arc<AtomicU8>,
    attached: Arc<AtomicBool>,
    interrupt: Arc<Notify>,
    _permit: OwnedSemaphorePermit,
}

async fn run_engine(mut task: EngineTask) {
    let result = drive_engine(&mut task).await;
    if let Err(error) = result
        && let Some(ready) = task.ready.take()
    {
        let _ = ready.send(Err(error));
    }
    task.state.store(3, Ordering::Release);
    task.cancel.cancel();
    if let Some(manager) = task.manager.upgrade() {
        manager
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&task.id);
    }
    let _ = task.done.send(true);
}

async fn drive_engine(task: &mut EngineTask) -> Result<(), SessionError> {
    let mut child = Command::new(&task.engine.program)
        .args(&task.engine.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            SessionError::new(
                "engine_start_failed",
                format!("Could not start configured inference engine: {error}"),
            )
        })?;
    let stdin = child.stdin.take().expect("piped engine stdin");
    let stdout = child.stdout.take().expect("piped engine stdout");
    let mut writer = FramedWrite::new(
        stdin,
        LinesCodec::new_with_max_length(MAX_ENGINE_LINE_BYTES),
    );
    let mut reader = FramedRead::new(
        stdout,
        LinesCodec::new_with_max_length(MAX_ENGINE_LINE_BYTES),
    );
    let start = serde_json::json!({
        "type":"start", "protocol_version":PROTOCOL_VERSION,
        "session_id":task.id, "sample_rate":SAMPLE_RATE,
        "channels":CHANNELS, "format":AUDIO_FORMAT, "model_path":task.engine.model_path,
    });
    let handshake = async {
        writer.send(start.to_string()).await.map_err(|e| {
            SessionError::new("engine_protocol", format!("Engine start write failed: {e}"))
        })?;
        match reader.next().await {
            Some(Ok(line)) => match serde_json::from_str::<EngineMessage>(&line) {
                Ok(EngineMessage::Ready {
                    protocol_version: PROTOCOL_VERSION,
                }) => Ok(()),
                Ok(EngineMessage::Error { message }) => {
                    Err(SessionError::new("engine_start_failed", message))
                }
                _ => Err(SessionError::new(
                    "engine_protocol",
                    "Engine must first reply with ready and protocol_version 1",
                )),
            },
            Some(Err(_)) => Err(SessionError::new(
                "engine_protocol",
                "Invalid or oversized engine handshake",
            )),
            None => Err(SessionError::new(
                "engine_start_failed",
                "Engine closed stdout before readiness",
            )),
        }
    };
    let ready = tokio::select! {
        _ = task.cancel.cancelled() => Err(SessionError::new("session_closed", "Session creation was cancelled")),
        result = tokio::time::timeout(STARTUP_TIMEOUT, handshake) => result.unwrap_or_else(|_| Err(SessionError::new("engine_timeout", "Engine handshake timed out"))),
    };
    if let Err(error) = ready {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(error);
    }
    task.state.store(1, Ordering::Release);
    if let Some(ready) = task.ready.take() {
        let _ = ready.send(Ok(()));
    }

    // Writing is a separate future: a stalled engine input must never gate reads.
    let cancel = task.cancel.clone();
    let events = task.events.clone();
    let interrupt = task.interrupt.clone();
    let (_unused_tx, unused_rx) = mpsc::channel(1);
    let mut commands = std::mem::replace(&mut task.commands, unused_rx);
    let mut input = tokio::spawn(async move {
        loop {
            let command = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = interrupt.notified() => EngineCommand::Interrupt,
                command = commands.recv() => match command { Some(command) => command, None => break },
            };
            let message = match command {
                EngineCommand::Audio(data) => {
                    serde_json::json!({"type":"audio", "data":STANDARD.encode(data)})
                }
                EngineCommand::Interrupt => serde_json::json!({"type":"interrupt"}),
            };
            let result = tokio::select! {
                _ = cancel.cancelled() => break,
                result = tokio::time::timeout(IO_TIMEOUT, writer.send(message.to_string())) => result,
            };
            if !matches!(result, Ok(Ok(()))) {
                let _ = events.try_send(EngineEvent::Error(SessionError::new(
                    "engine_io",
                    "Engine input write failed or timed out",
                )));
                cancel.cancel();
                break;
            }
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            writer.send("{\"type\":\"close\"}".to_owned()),
        )
        .await;
    });
    let expiry = tokio::time::sleep(ATTACH_TIMEOUT);
    tokio::pin!(expiry);
    let mut expiry_checked = false;
    let result = loop {
        tokio::select! {
            _ = task.cancel.cancelled() => break Ok(()),
            _ = &mut expiry, if !expiry_checked => {
                expiry_checked = true;
                if !task.attached.load(Ordering::Acquire) {
                    break Err(SessionError::new("session_closed", "Audio connection was not attached within 60 seconds"));
                }
            },
            result = child.wait() => {
                break Err(SessionError::new("engine_exited", match result {
                    Ok(status) => format!("Inference engine exited with {status}"),
                    Err(error) => format!("Could not wait for inference engine: {error}"),
                }));
            },
            line = reader.next() => {
                let event = match line {
                    Some(Ok(line)) => match serde_json::from_str::<EngineMessage>(&line) {
                        Ok(EngineMessage::Audio { data }) => match STANDARD.decode(data) {
                            Ok(audio) => match validate_audio(&audio) {
                                Ok(()) => EngineEvent::Audio(audio),
                                Err(_) => break Err(SessionError::new("engine_protocol", "Engine emitted an invalid PCM frame")),
                            },
                            Err(_) => break Err(SessionError::new("engine_protocol", "Engine emitted invalid base64 audio")),
                        },
                        Ok(EngineMessage::Interrupted) => EngineEvent::Interrupted,
                        Ok(EngineMessage::Error { message }) => break Err(SessionError::new("engine_error", message)),
                        _ => break Err(SessionError::new("engine_protocol", "Unexpected engine message")),
                    },
                    Some(Err(_)) => break Err(SessionError::new("engine_protocol", "Invalid UTF-8 or oversized engine output line")),
                    None => break Err(SessionError::new("engine_exited", "Engine closed its output stream")),
                };
                let result = tokio::select! {
                    _ = task.cancel.cancelled() => break Ok(()),
                    result = tokio::time::timeout(IO_TIMEOUT, task.events.send(event)) => result,
                };
                if !matches!(result, Ok(Ok(()))) {
                    break Err(SessionError::new("backpressure", "Audio consumer is too slow or disconnected"));
                }
            }
        }
    };
    // Queue the terminal reason before cancellation wakes the socket task.
    if let Err(error) = &result {
        let _ = task.events.try_send(EngineEvent::Error(error.clone()));
    }
    task.cancel.cancel();
    if tokio::time::timeout(IO_TIMEOUT, &mut input).await.is_err() {
        input.abort();
        let _ = input.await;
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_frames_have_bounded_even_length() {
        assert!(validate_audio(&[0, 0]).is_ok());
        assert!(validate_audio(&[]).is_err());
        assert!(validate_audio(&[0]).is_err());
        assert!(validate_audio(&vec![0; MAX_AUDIO_BYTES + 2]).is_err());
    }

    #[tokio::test]
    async fn missing_engine_is_explicit_and_does_not_reserve_a_slot() {
        let manager = SessionManager::new(None);
        let error = manager.create().await.unwrap_err();
        assert_eq!(error.code, "backend_unavailable");
        assert_eq!(error.http_status_code(), 503);
        assert_eq!(manager.status().active_sessions, 0);
    }
}

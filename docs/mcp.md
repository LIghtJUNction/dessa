# MCP transports and tools

Dessa exposes session controls over MCP stdio and Streamable HTTP. Audio uses the same process's HTTP WebSocket service so input and output can continue independently of tool calls. The implementation uses [official `rmcp` 3.10](https://github.com/modelcontextprotocol/rust-sdk) for protocol framing, version handling, and HTTP transport.

MCP availability does not imply model availability. As checked on 2026-11-17, this repository has not verified public Block Dessa weights or an inference API. Without a configured engine, status and discovery work and session creation returns a structured `backend_unavailable` tool error.

## stdio

```sh
dessa mcp
dessa mcp --transport stdio --engine /absolute/path/to/your-engine
```

The default stdio command binds a companion HTTP/audio server to `127.0.0.1` on an operating-system-assigned free port. It shares the same session manager with MCP. Use `server_status` to discover `http_base_url`; `session_create` and `session_get` include an `audio_url`. No separate HTTP process is needed, and a second process would have a different session registry.

A generic MCP client configuration is:

```json
{
  "mcpServers": {
    "dessa": {
      "command": "dessa",
      "args": ["mcp", "--transport", "stdio"],
      "env": {
        "DESSA_ENGINE": "/absolute/path/to/your-engine"
      }
    }
  }
}
```

Replace the engine path with an executable implementing the [engine protocol](engine-protocol.md), or omit `env` to inspect the unconfigured service. The client must be able to find `dessa` on PATH; use an absolute executable path when its process environment differs from your shell.

All stdout lines are UTF-8 JSON-RPC messages. Startup addresses, logs, and errors go to stderr. Closing stdin shuts down MCP, the companion listener, and its sessions. `--host`, `--port`, `--token`, `--allow-origin`, and `--public-base-url` configure the companion just as they configure `dessa http`.

## Streamable HTTP

```sh
dessa mcp --transport http --host 127.0.0.1 --port 8765
```

The endpoint is `http://127.0.0.1:8765/mcp`. `--transport streamable-http` is an alias for `--transport http`. `dessa http` also exposes `/mcp`, so choose either entry point for an HTTP deployment.

MCP uses the same bearer-token, Host, Origin, CORS, and 256 KiB request-body policy as the HTTP API. Non-loopback binds require a token. Configure an HTTP-capable MCP client with the endpoint and, when enabled, `Authorization: Bearer …`. Browser audio WebSocket authentication is documented separately in the [HTTP API](http-api.md#authentication-and-browser-access).

The SDK serves MCP 2026-07-28 without connection-level sessions and retains support for legacy initialization. Modern requests carry per-request protocol metadata and matching routing headers. The endpoint can produce JSON or request-scoped SSE; clients must accept both. This is Streamable HTTP, not the old two-endpoint HTTP+SSE transport.

The server is configured for stateless legacy HTTP operation too. Application audio-session IDs are independent of MCP transport state; use the IDs returned by `session_create`, never an MCP transport/session header.

## Tools

| Tool | Arguments | Result / behavior |
| --- | --- | --- |
| `server_status` | `{}` | Service status, HTTP base URL, audio transport, and official model page. |
| `session_create` | `{}` | Wait for engine readiness and return `session` plus `audio_url`. |
| `session_get` | `{"session_id":"..."}` | Return current session information and audio URL. |
| `session_list` | `{}` | Return `{"sessions":[...]}` with session information and audio URLs. |
| `session_interrupt` | `{"session_id":"..."}` | Queue interruption while retaining input; instruct the client to clear its playback queue. |
| `session_close` | `{"session_id":"..."}` | Close the session and release its engine. |

The session ID is required for targeted operations. Session creation has no voice or sample-rate parameters in version 1: audio is PCM S16LE, mono, 24,000 Hz. A successful creation consumes a session slot; attach its audio WebSocket within 60 seconds, and close the session when finished.

Tool results carry JSON in `structuredContent`. For example, an illustrative successful `session_create` result contains:

```json
{
  "session": {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "state": "ready",
    "audio_path": "/v1/sessions/550e8400-e29b-41d4-a716-446655440000/audio",
    "sample_rate": 24000,
    "channels": 1,
    "format": "pcm_s16le",
    "created_at_unix_ms": 0
  },
  "audio_url": "ws://127.0.0.1:8765/v1/sessions/550e8400-e29b-41d4-a716-446655440000/audio"
}
```

Runtime failures use `isError: true` and `structuredContent.error` with a stable code and human-readable message. For example, a missing engine is a tool failure, not a successful empty session. Malformed MCP requests and unknown tools remain protocol errors handled by the SDK.

The tools do not capture a microphone, play audio, download models, update executables, or remove files. They control the service's existing session manager. An MCP client that has no audio-capable component can inspect and manage sessions but cannot have a voice conversation using tool text alone.

## Modern HTTP request example

This request calls `server_status` without an initialization handshake. Add an Authorization header if the listener requires one:

```sh
curl http://127.0.0.1:8765/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' \
  -H 'Mcp-Name: server_status' \
  --data-binary @- <<'JSON'
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "tools/call",
  "params": {
    "name": "server_status",
    "arguments": {},
    "_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientCapabilities": {},
      "io.modelcontextprotocol/clientInfo": {
        "name": "manual-check",
        "version": "1"
      }
    }
  }
}
JSON
```

Headers and body metadata must agree. The SDK rejects mismatches instead of executing a different method than a proxy or client sees. Prefer an MCP SDK for ordinary integrations so version negotiation, error handling, and streaming responses remain consistent.

## Protocol references and verification

- [MCP stdio specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio)
- [MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)
- [Official Rust SDK](https://github.com/modelcontextprotocol/rust-sdk)
- [Implementation](../src/mcp.rs) and [wire tests](../tests/mcp.rs)

The wire tests cover modern discovery, legacy initialization, header mismatch handling, explicit unavailable-engine errors, and real stdio process shutdown with a reachable companion listener. They establish transport behavior, not model inference or voice quality.

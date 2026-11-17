# HTTP API and duplex audio

Start the service with `dessa http --host 127.0.0.1 --port 8765`. The same API runs alongside `dessa mcp`; stdio mode uses a free loopback port by default. `--port 0` requests a free port explicitly, and the resolved address is printed to stderr.

The API manages streaming sessions for an explicitly configured engine. It does not implement Block Dessa inference. Without `--engine` or `DESSA_ENGINE`, health and status remain available, while readiness and session creation report `backend_unavailable`. See the [engine protocol](engine-protocol.md).

The [OpenAPI 3.1 document](openapi.json) describes the HTTP control routes and is also served at `/openapi.json` under the same access policy. WebSocket frame semantics are defined below; MCP has its own protocol specification.

## Routes

| Method | Path | Successful response |
| --- | --- | --- |
| `GET` | `/healthz` | 200: HTTP process status and CLI version. |
| `GET` | `/readyz` | 200: successful temporary engine handshake. |
| `GET` | `/v1/status` | 200: configuration and active-session counts. |
| `GET` | `/openapi.json` | 200: the OpenAPI 3.1 document. |
| `GET` | `/v1/sessions` | 200: `{"sessions":[...]}`. |
| `POST` | `/v1/sessions` | 201: a new session, after its engine becomes ready. |
| `GET` | `/v1/sessions/{id}` | 200: session information. |
| `DELETE` | `/v1/sessions/{id}` | 204: session closed; no response body. |
| `POST` | `/v1/sessions/{id}/interrupt` | 202: interruption queued; no response body. |
| `GET` with WebSocket upgrade | `/v1/sessions/{id}/audio` | 101: one full-duplex audio connection. |
| MCP transport | `/mcp` | [Streamable HTTP MCP](mcp.md). |

`POST /v1/sessions` and the interruption endpoint require no request body. Version 1 uses one fixed audio format, so there are no model, voice, codec, or sample-rate parameters in session creation.

`/readyz` creates an engine process, waits for its readiness handshake, closes it, and waits for cleanup. Its response is `{"ready":true,"engine_handshake":true,"inference_verified":false}`. This can load a model and occupy a session slot; use `/healthz` for frequent process-liveness probes. A successful readiness response does not evaluate generated speech.

`/v1/status` reports:

```json
{
  "engine_configured": false,
  "active_sessions": 0,
  "max_sessions": 16,
  "protocol_version": 1,
  "upstream_model_available": false
}
```

`engine_configured` means an executable was supplied, not that it successfully started. `active_sessions` includes engines still starting. `upstream_model_available` records this project's verified upstream availability; it does not perform a live network lookup.

## Create and connect

With a working engine configured:

```sh
curl -X POST http://127.0.0.1:8765/v1/sessions
```

The following is an illustrative response; the ID and timestamp are generated at runtime:

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "state": "ready",
  "audio_path": "/v1/sessions/550e8400-e29b-41d4-a716-446655440000/audio",
  "sample_rate": 24000,
  "channels": 1,
  "format": "pcm_s16le",
  "created_at_unix_ms": 0
}
```

Connect to `ws://127.0.0.1:8765` plus `audio_path`, or use `wss://` behind TLS. A session accepts exactly one audio connection. Attach within 60 seconds of engine readiness; otherwise it is closed. Disconnecting closes the session rather than retaining resumable conversational state. Create a new session to reconnect.

The first server WebSocket message is text:

```json
{"type":"session","session":{"id":"...","state":"connected","audio_path":"...","sample_rate":24000,"channels":1,"format":"pcm_s16le","created_at_unix_ms":0}}
```

### Audio frames

Send raw PCM in binary WebSocket messages. The server also sends raw PCM in binary messages. Each message must contain 2–48,000 bytes with an even byte count. There is no WAV header and no base64 wrapping on WebSocket. Base64 is used only on the subprocess pipe.

Input and output are independent streams. Keep consuming output while sending microphone audio, including during silence and while the engine speaks. The client is responsible for microphone permission, channel conversion, resampling to 24,000 Hz, little-endian encoding, and playback buffering. A 20 ms chunk contains 480 samples or 960 bytes; chunk duration is a client choice, not a latency guarantee.

### Controls and interruption

| Direction | Text message | Behavior |
| --- | --- | --- |
| Client → server | `{"type":"interrupt"}` | Request an interruption without closing audio input. |
| Client → server | `{"type":"close"}` | Close the session. |
| Server → client | `{"type":"interrupted"}` | Forward the engine's interruption acknowledgement. |
| Server → client | `{"type":"error","error":{"code":"...","message":"..."}}` | Report a terminal stream error, followed by connection closure. |

Clear the client's queued playback when requesting an interruption. The engine must cancel its pending speech and acknowledge it; the toolkit does not infer speech boundaries or erase bytes already delivered. The HTTP interruption endpoint and MCP `session_interrupt` invoke the same session control path. HTTP 202 means the request was accepted, not that the engine has acknowledged it.

Closing the WebSocket, sending the `close` control, or deleting the session triggers engine cleanup. A second connection attempt returns 409. A session removed after shutdown returns 404 on subsequent lookups.

## Authentication and browser access

All HTTP routes, including health, readiness, MCP, and WebSocket upgrades, use the same access policy. The default loopback listener can run without a token. A non-loopback bind requires a nonempty token without whitespace; supply it through `DESSA_TOKEN` or `--token`.

For HTTP, MCP over HTTP, and native WebSocket clients, provide:

```http
Authorization: Bearer YOUR_TOKEN
```

The token authorizes access to the whole service, including all sessions. There are no user accounts or per-user session boundaries in this version. Keep it in the service/client secret configuration and use HTTPS/WSS or a trusted tunnel for traffic outside the host. The service itself does not terminate TLS.

Browser WebSocket APIs cannot set an `Authorization` header. For that upgrade only, the service also accepts two subprotocols: `dessa.pcm.v1` and `dessa.auth.` followed by the UTF-8 token encoded as unpadded base64url. It negotiates only `dessa.pcm.v1` back to the client. This encoding does not encrypt the token; configure proxies to redact `Authorization` and `Sec-WebSocket-Protocol` from logs.

```js
// `token` is supplied by the application's secret/session handling.
function openAudio(audioUrl, token) {
  const protocols = ["dessa.pcm.v1"];
  if (token) {
    const bytes = new TextEncoder().encode(token);
    const encoded = btoa(String.fromCharCode(...bytes))
      .replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
    protocols.push(`dessa.auth.${encoded}`);
  }
  const socket = new WebSocket(audioUrl, protocols);
  socket.binaryType = "arraybuffer";
  return socket;
}
```

This browser credential form is accepted only on the audio WebSocket upgrade, not on other HTTP or MCP requests. Do not combine it with an Authorization header. Query-string tokens are not supported.

### Origins and CORS

When present, `Origin` must exactly match an allowed origin. Local HTTP origins for the actual loopback listener port are allowed automatically. Add an application origin with `--allow-origin https://app.example.com`; repeat the option for more origins. Wildcards, paths, credentials, query strings, fragments, and trailing slashes are not accepted.

For allowed origins, responses include the corresponding CORS allow-origin header. Preflight OPTIONS requests are checked for Host and Origin and can proceed without the bearer token; the actual request still requires it. Supported preflight methods are GET, POST, DELETE, and OPTIONS. Accepted headers cover Authorization, Content-Type, Accept, and the SDK's MCP protocol/routing headers.

Loopback listeners also check `Host` to prevent rebinding a remote hostname to localhost. Reverse proxies must either forward the internal loopback Host and port or use an explicitly allowed public origin/authority. `--public-base-url https://voice.example.com` controls advertised MCP audio URLs; it does not add that origin to the access policy. Configure `--allow-origin` separately where appropriate.

## Errors and limits

Application errors use an HTTP status plus:

```json
{"error":{"code":"backend_unavailable","message":"No inference engine configured..."}}
```

| HTTP status | Application codes / condition |
| --- | --- |
| 400 | `invalid_audio`, `invalid_message` |
| 401 | `unauthorized`; response includes `WWW-Authenticate: Bearer` |
| 403 | `invalid_host`, `invalid_origin` |
| 404 | `session_not_found`, `not_found` |
| 409 | `session_attached`, `session_closed` |
| 413 | HTTP request body exceeds 256 KiB |
| 429 | `session_limit`, `backpressure` |
| 502 | Engine protocol, I/O, explicit engine error, or unexpected engine exit |
| 503 | `backend_unavailable`, `engine_start_failed`, `engine_timeout` |

Framework-level rejections, such as a missing WebSocket upgrade or an oversized HTTP body, may use a different response body. After WebSocket upgrade, errors travel as stream messages and closure rather than HTTP status codes.

There are at most 16 concurrent sessions. Input and output queues each hold up to eight audio chunks. Engine startup has a 30-second deadline; queue pressure and engine writes have a five-second deadline. WebSocket writes also time out after five seconds. See [engine limits](engine-protocol.md#limits-and-lifecycle) for the complete process contract.

The transport does not write audio recordings to disk. An operator-supplied engine has its own data handling and resource requirements. The API has no built-in speech recognition, voice selection, turn detection, WebRTC, compressed audio, or automatic resampling. Source: [`src/http.rs`](../src/http.rs) and [`src/session.rs`](../src/session.rs).

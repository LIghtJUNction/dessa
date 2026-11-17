# Engine subprocess protocol

This document defines version 1 of the **dessa toolkit's** engine protocol. It is an adapter boundary implemented by this repository, not a specification of Block's model architecture or an official Block inference API. As checked on 2026-11-17, [the official Dessa page](https://block.xyz/dessa) does not establish a public model/runtime release that this project can integrate or verify.

## Process boundary

Run the service with `--engine <executable>` and optional repeated `--engine-arg=VALUE` arguments. The service invokes the executable directly without shell expansion and starts one process for each session. Loading a model, running its computation, and deciding what audio to generate are the engine's responsibilities.

The service writes newline-delimited UTF-8 JSON to the engine's stdin and reads the same format from its stdout. Every message occupies one line; encoded audio is standard padded base64. Engine stdout must contain protocol messages only. Engine stderr is currently discarded, so diagnostic output there does not contaminate the protocol and is not available through this API.

The engine is a trusted executable selected by the operator. It runs with the service process's operating-system permissions and inherited environment; this protocol is not a process sandbox. The model manifest cannot specify or execute an engine.

## Startup handshake

The service sends `start` immediately after spawning the process:

```json
{
  "type": "start",
  "protocol_version": 1,
  "session_id": "550e8400-e29b-41d4-a716-446655440000",
  "sample_rate": 24000,
  "channels": 1,
  "format": "pcm_s16le",
  "model_path": "/absolute/path/to/installed/payload"
}
```

The formatted examples in this document are for readability. On the pipe, serialize each object as a single line followed by `\n`.

`model_path` is the selected model's payload directory, or JSON `null` when no model is installed. The value is captured when the service starts. An engine may use its own configured model source; it must report a startup error when it cannot run with the supplied configuration. Updating artifacts does not hot-reload an existing service or its engines.

The engine's first reply must be:

```json
{"type":"ready","protocol_version":1}
```

The engine should send this reply only after initialization is complete and it can accept audio. The service accepts no alternate protocol version, stdout banner, or audio message before `ready`. The startup deadline is 30 seconds. Failure to start, invalid readiness, EOF, or timeout fails session creation and releases the process and session slot.

For an explicit initialization failure, the first reply can be:

```json
{"type":"error","message":"Model files are missing or incompatible"}
```

`GET /readyz` performs this same handshake with a temporary session, then closes it. It proves protocol readiness only; it does not run a speech-quality test or verify that the supplied engine implements Dessa.

## Messages after readiness

| Direction | JSON message | Meaning |
| --- | --- | --- |
| Service → engine | `{"type":"audio","data":"AAA="}` | Input audio chunk. |
| Engine → service | `{"type":"audio","data":"AAA="}` | Output audio chunk. |
| Service → engine | `{"type":"interrupt"}` | Request cancellation of pending speech output while input remains open. |
| Engine → service | `{"type":"interrupted"}` | Acknowledge the interruption to the audio client. |
| Engine → service | `{"type":"error","message":"..."}` | Report a terminal engine failure. |
| Service → engine | `{"type":"close"}` | Best-effort shutdown notification. |

`AAA=` is one zero-valued PCM sample, used only to illustrate the encoding. It is not generated speech or a runnable inference fixture.

Each decoded audio chunk must contain an even number of bytes between 2 and 48,000 inclusive. Audio is signed 16-bit little-endian PCM at 24,000 samples per second with one channel. Empty chunks, odd byte counts, oversized chunks, and malformed base64 fail the session. There is no WAV header, codec negotiation, text transcript, or end-of-turn message in version 1.

## Duplex execution and interruption

An engine must read stdin and produce stdout independently. It may emit audio whenever its model decides to speak, including before or while input audio arrives. Waiting for stdin EOF or for a synthetic end-of-turn marker would prevent the intended continuous conversation. The toolkit uses separate input-writing and output-reading tasks so a blocked direction does not serially gate the other.

On `interrupt`, the engine should cancel pending speech generation and discard output that belongs to the interrupted response before emitting `interrupted`. It should continue accepting input and keep conversational state according to its model. The audio client must clear any already buffered playback; bytes already delivered cannot be retracted by the service.

Interruption is signaled separately from the bounded input-audio queue and is selected before the next queued audio write. Repeated pending interrupts may be coalesced. An interrupt cannot preempt a pipe write already in progress; blocked writes are subject to the I/O deadline. These mechanics do not establish a real-model response-latency guarantee.

## Limits and lifecycle

| Limit | Value |
| --- | --- |
| Concurrent engine sessions | 16, including sessions still starting |
| Audio chunks per input/output queue | 8 |
| Decoded audio chunk | 2–48,000 bytes, even length |
| Engine JSON line | At most 96,000 bytes |
| Startup handshake | 30 seconds |
| Attach first audio WebSocket after readiness | 60 seconds |
| Input write / queue or output backpressure deadline | 5 seconds |
| Best-effort `close` write | 200 milliseconds |

Attach an audio client promptly after creating the session. A ready session that receives no audio connection within 60 seconds is closed. Once attached, the session accepts exactly one audio connection and ends when that connection closes. There is no reconnect/resume protocol or attached-session idle timeout in this version.

Deleting a session, closing its WebSocket, service shutdown, or a terminal protocol/I/O error cancels the session. The service attempts to send `close`, terminates the direct engine child, waits for it to exit, and removes the session from its registry. An adapter should keep its work within that child and release any resources it owns when stdin closes or the process is terminated.

## Adapter implementation checklist

1. Parse `start`, verify the version and audio format, and load the intended model.
2. Emit exactly one `ready` response after initialization succeeds.
3. Run independent input and generation loops using the specified PCM format.
4. Bound internal queues and handle `interrupt` without stopping audio input.
5. Emit complete JSON lines, keep them within the line limit, and flush output promptly.
6. Treat `close`, stdin EOF, or termination as session shutdown.

The executable in `--engine` must implement these behaviors. The toolkit does not convert an arbitrary Python script, model file, OpenAI endpoint, or other voice server into this protocol automatically. The implementation is in [`src/session.rs`](../src/session.rs).

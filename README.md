# dessa

<!-- readmeter:views -->
![README](https://github.com/LIghtJUNction/gh-readmeter/releases/download/portfolio-readmeters/repo-1461423400.gif)![README views (estimated)](https://img.shields.io/badge/dynamic/json?url=https%3A%2F%2Fapi.github.com%2Frepos%2FLIghtJUNction%2Fgh-readmeter%2Freleases%2Fassets%2F872130434&query=%24.download_count&label=README%20%E6%9F%A5%E7%9C%8B%E6%AC%A1%E6%95%B0%EF%BC%88%E4%BC%B0%E7%AE%97%EF%BC%89&style=flat-square&labelColor=24292f&color=087f70)
<!-- /readmeter:views -->

Rust CLI and service toolkit for model artifact management and full-duplex speech sessions.

**Upstream status — checked 2026-11-17:** [Block's official Dessa page](https://block.xyz/dessa) provides recordings, a waitlist, and limited research access. An official public model download, model license, and inference interface have not been verified. This independent project is not affiliated with Block. It does not contain a Dessa inference implementation or claim verified Dessa inference.

The toolkit implements downloads, lifecycle commands, HTTP audio transport, and MCP controls. A real conversation requires a separately supplied inference engine implementing the [engine protocol](docs/engine-protocol.md). Downloaded weights, a running server, and a completed engine handshake are reported separately.

## Install from source

Use a current stable Rust toolchain:

```sh
git clone https://github.com/LIghtJUNction/dessa.git
cd dessa
cargo install --path . --locked
dessa --help
```

After a maintainer publishes the crate successfully, registry installation is `cargo install dessa --locked`. The presence of a release workflow does not mean the crate has already been published.

## Commands

| Command | Behavior |
| --- | --- |
| `dessa setup --manifest <path-or-url>` | Download, resume, and verify artifacts; activate them after verification. |
| `dessa status` | Print the CLI version, data directory, installed-model receipt, and recorded upstream availability as JSON. |
| `dessa update --model` | Re-read the installed manifest source and install the new verified revision. |
| `dessa update --cli` | Update a Cargo-managed CLI from crates.io when a newer stable version exists. |
| `dessa update --all` | Update the model and then the CLI. |
| `dessa uninstall --model` | Remove managed model installations and incomplete downloads. |
| `dessa uninstall --cli` | Uninstall the current Cargo-managed CLI. |
| `dessa uninstall --all` | Uninstall managed models and the Cargo-managed CLI. |
| `dessa http --host 127.0.0.1 --port 8765` | Serve the HTTP API, audio WebSockets, and `/mcp`. |
| `dessa mcp` | Serve MCP on stdio and start a loopback HTTP audio companion on a free port. |
| `dessa mcp --transport http --host 127.0.0.1 --port 8765` | Serve Streamable HTTP MCP and the HTTP/audio API. |

Lifecycle commands require exactly one of `--cli`, `--model`, or `--all`. The requested `-all` spelling is accepted as an alias for `--all`. Use `--dry-run` with update or uninstall to inspect the selected operations without changing files or making network requests.

### Model installation and updates

```sh
# Use a manifest obtained from a source you trust and are authorized to use.
dessa setup --manifest ./model-manifest.json

# Repeat the same command after a network interruption; partial downloads resume.
dessa setup --manifest ./model-manifest.json

# Re-read the recorded source, or supply a replacement manifest.
dessa update --model
dessa update --model --manifest ./new-model-manifest.json
dessa uninstall --model --dry-run
```

`dessa setup` without a manifest returns the explicit upstream-unavailable message. There is no guessed model URL or substitute model. A manifest specifies artifact URLs, sizes, SHA-256 hashes, revision, and license metadata; see [model manifests](docs/model-manifest.md).

Downloads use HTTP ranges and validators when resuming, verify the complete file, and activate a revision only after every artifact passes validation. A failed update leaves the previous installation selected. HTTPS is required for remote downloads; loopback HTTP is permitted for local mirrors and tests. Manifest installation does not execute scripts or install an inference runtime.

The default data directory follows the operating system's application-data convention. `dessa status` prints the resolved location. Set `--data-dir <directory>` or `DESSA_DATA_DIR` to choose one. Model uninstall is scoped to the managed `models/` child; it preserves other application files and the CLI. Previous verified revisions are retained until model uninstall.

CLI update and uninstall require a matching Cargo installation receipt and operate on that installation's root. A binary run from `target/`, copied manually, or installed by another package manager is not eligible for self-modification; update or remove it with its installation method. `--all` checks CLI ownership before changing models. The two components are processed sequentially, not as a single rollback transaction.

### Start a service

```sh
# Starts status and protocol endpoints; inference requests report unavailable.
dessa http --host 127.0.0.1 --port 8765

# Supply your engine executable when it implements the documented protocol.
dessa http --host 127.0.0.1 --port 8765 \
  --engine /absolute/path/to/your-engine \
  --engine-arg=--your-engine-option
```

The engine path above is a placeholder for your executable. Arguments are passed literally, without a shell. `DESSA_ENGINE` can supply the engine path. At server startup, the selected model's payload directory is captured and passed to every engine process as `model_path`; restart the service after changing the selected model.

Inspect the running service with:

```sh
curl http://127.0.0.1:8765/healthz
curl http://127.0.0.1:8765/v1/status
curl http://127.0.0.1:8765/readyz
```

`/healthz` checks the HTTP process. `/v1/status` reports configuration and session counts. `/readyz` starts a temporary engine, validates its handshake, and reaps it; it returns 503 without an engine. A successful handshake is not a model-quality or inference test.

## Full-duplex audio

Create a session with `POST /v1/sessions`, then connect to its `audio_path` using WebSocket. Send input PCM frames while independently consuming output PCM frames. The wire format is signed 16-bit little-endian PCM, mono, 24,000 Hz; one second contains 48,000 bytes. The service does not wait for input to stop before forwarding output.

Each session has one audio connection and one engine subprocess. Clients capture/play audio and perform any resampling themselves. Send `{"type":"interrupt"}` to request a speech interruption while keeping the input stream open, and clear the client's playback queue. Closing the WebSocket or deleting the session releases the engine. Details, examples, error codes, and limits are in the [HTTP API](docs/http-api.md).

## MCP

An MCP client's stdio configuration can launch the installed executable:

```json
{
  "mcpServers": {
    "dessa": {
      "command": "dessa",
      "args": ["mcp", "--transport", "stdio"]
    }
  }
}
```

For usable speech sessions, also configure `--engine` or `DESSA_ENGINE` in that process. The stdio server starts its HTTP audio companion automatically; `server_status` returns the bound URL, and `session_create` returns the audio WebSocket URL. All diagnostics go to stderr, keeping stdout available exclusively for MCP messages.

The six tools are `server_status`, `session_create`, `session_get`, `session_list`, `session_interrupt`, and `session_close`. Streamable HTTP uses `/mcp`. Both transports use the [official Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk), including modern and legacy version handling. See [MCP configuration and requests](docs/mcp.md).

## Network configuration

The default listener is `127.0.0.1`. Binding outside loopback requires a nonempty bearer token, supplied with `DESSA_TOKEN` or `--token`. The token protects the HTTP API, MCP endpoint, and WebSocket upgrade. Browser origins are validated; add exact origins with repeated `--allow-origin` options.

Use a TLS-terminating reverse proxy for access over an untrusted network. Set `--public-base-url https://voice.example.com` when clients need externally reachable audio URLs; this option changes advertised URLs, not the bind address, TLS, or access policy. Browser WebSocket authentication and proxy configuration are covered in the [HTTP API](docs/http-api.md#authentication-and-browser-access).

## Development and releases

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo package --locked
```

The tests exercise interrupted downloads and integrity checks, model ownership boundaries, synthetic audio transport, HTTP policy, and MCP stdio/HTTP behavior. Synthetic engine fixtures test transport and lifecycle behavior; they do not demonstrate Dessa inference. No real-model latency, memory, or quality benchmark is claimed.

CI is configured for Linux, macOS, and Windows. The release workflow supports version bumps and crates.io publication using the repository's `CARGO_REGISTRY_TOKEN` secret. See [releasing](docs/releasing.md) for inputs, tag behavior, and recovery steps.

## Documentation

- [Model manifests and storage](docs/model-manifest.md)
- [Engine subprocess protocol](docs/engine-protocol.md)
- [HTTP API and duplex audio](docs/http-api.md)
- [OpenAPI 3.1 specification](docs/openapi.json)
- [MCP transports and tools](docs/mcp.md)
- [Release procedure](docs/releasing.md)

## License

The toolkit is [MIT licensed](LICENSE). Model weights and external inference engines retain their own licenses. This repository does not grant rights to an unreleased Block model.

# Changelog

## 0.1.0

- Add model setup and updates from explicit manifests, with HTTP range resume,
  bounded streaming, SHA-256 verification, and atomic activation.
- Add separate model and Cargo-managed CLI update/uninstall commands.
- Add an HTTP session API and binary PCM WebSocket with independent input and output.
- Add an external inference-engine protocol with readiness checks and process cleanup.
- Add MCP over stdio and Streamable HTTP through the official Rust SDK.
- Add cross-platform CI, version bump automation, crates.io publishing, and release archives.

Official Block Dessa weights and an inference contract are not publicly verified
as of 2026-11-17. This release implements the toolkit and engine adapter interface;
it does not bundle or implement the unreleased model.

# dessa

Rust command-line and service toolkit for managing full-duplex speech model deployments.

## Upstream availability

As of 2026-11-17, [Block's official Dessa page](https://block.xyz/dessa) provides demonstrations and a waitlist. A public model download, model license, and inference contract have not been verified. This independent project is not affiliated with Block.

The toolkit will distinguish downloaded artifacts, a configured inference engine, and successful engine readiness. It will not present an audio echo or arbitrary weights as Dessa inference.

## Project scope

- Resumable, verified model artifact installation with `dessa setup`.
- Separate CLI/model update and uninstall operations.
- HTTP API with independent audio input/output over WebSocket.
- MCP over stdio and Streamable HTTP using the official Rust SDK.
- Version-bump release automation and crates.io publishing.

Implementation and validation are in progress.

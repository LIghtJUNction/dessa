//! Model lifecycle and streaming service primitives used by the `dessa` CLI.
//!
//! Inference requires an explicitly configured engine. See the repository's
//! engine protocol documentation for the independent input/output contract.

pub mod cli;
pub mod http;
pub mod lifecycle;
pub mod mcp;
pub mod model;
pub mod session;

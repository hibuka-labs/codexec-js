//! Embedded QuickJS code-cell backend.
//!
//! One resident interpreter behind a single [`agent_base::Tool`]. See the
//! crate README for the capability surface and the threading requirement.

pub mod errors;
pub mod rewrite;

/// Crate version, for logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
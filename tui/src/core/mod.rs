//! Domain + I/O. Depends on `crate::types` only (never `app`, `editor`, `ui`).
//!
//! **Owner: core builder.** The `pub` signatures in these files are the frozen contract
//! `app` codes against: keep names, parameters and return types; add private helpers
//! and new `pub` items freely. Replace `todo!()` bodies; drop the `allow` once a file
//! is implemented.

pub mod cli;
pub mod clipboard;
pub mod config;
pub mod diff;
pub mod dq_sizes;
pub mod extensions;
pub mod fs;
pub mod git;
pub mod json;
pub mod keybindings;
pub mod lsp;
pub mod remote;
pub mod review;
pub mod search;
pub mod servers;
pub mod session;

/// Milliseconds since the Unix epoch (what every `touchedAt` / `at` / `mtime` uses).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

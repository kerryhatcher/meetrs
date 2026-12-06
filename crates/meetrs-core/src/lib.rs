//! meetrs-core — shared audio capture, chunking, transcription, and storage library.
//!
//! Captures microphone + system audio into one synchronized stream, writes WAV
//! chunks split on natural pauses so a crash costs at most one chunk, and
//! transcribes each chunk locally as soon as it lands. State and a full-text
//! index over transcripts live in SQLite at `~/.meetrs/meetrs.db`.
//!
//! Used by the `meetrs` CLI/TUI and `meetrs-gui` binaries; its modules carry
//! no external semver promise.
#![expect(
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::new_without_default,
    reason = "internal workspace crate; public API is not semver-stable"
)]
pub mod capture;
pub mod chunk;
pub mod compress;
pub mod config;
pub mod db;
#[expect(unsafe_code, reason = "flock(2) through libc; one documented call")]
pub mod lock;
pub mod model;
pub mod r2;
pub mod session;
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "responsibility_spawnattrs / proc_pidpath FFI; each block has a SAFETY comment"
)]
pub mod tcc;
pub mod transcribe;
pub mod types;
pub mod vad;

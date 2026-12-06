//! meetrs — terminal meeting recorder.
//!
//! Captures microphone + system audio into one synchronized stream, writes WAV
//! chunks split on natural pauses so a crash costs at most one chunk, and
//! transcribes each chunk locally as soon as it lands. State and a full-text
//! index over transcripts live in SQLite at `~/.meetrs/meetrs.db`.
//!
//! The library exists so the binaries stay thin wrappers and so the code can be
//! tested as a library. Its only public API is [`cli::run`] and, with the `gui`
//! feature, [`gui::run`]; every other module is internal and carries no semver
//! promise.
mod capture;
mod chunk;
mod compress;
mod config;
mod db;
#[expect(unsafe_code, reason = "flock(2) through libc; one documented call")]
mod lock;
mod model;
mod r2;
mod session;
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "responsibility_spawnattrs / proc_pidpath FFI; each block has a SAFETY comment"
)]
mod tcc;
mod transcribe;
mod types;
mod ui;
mod vad;

pub mod cli;
#[cfg(feature = "gui")]
pub mod gui;

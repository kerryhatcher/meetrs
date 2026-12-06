//! Command-line entry point: argument dispatch and the recording session.

use crate::ui;
use anyhow::{Context, Result};
use meetrs_core::session::{self, Note, RING_SAMPLES};
#[cfg(target_os = "macos")]
use meetrs_core::tcc;
use meetrs_core::{capture, compress, config, db, lock, r2, transcribe};
use std::time::Duration;

/// Flags the first argument may be. Anything else starting with `-` is an error.
const KNOWN_FLAGS: &[&str] = &[
    "-h",
    "--help",
    "-V",
    "--version",
    "--search",
    "--reindex",
    "--upload",
    "--compress",
    "--check",
];

const HELP: &str = "\
meetrs: terminal meeting recorder. Captures microphone and system audio in
chunks, and transcribes each chunk locally.

usage:
  meetrs                        record until you quit (Ctrl-C or q)
  meetrs --search <query>       full-text search across every transcript
  meetrs --reindex              rebuild the search index from the files on disk
  meetrs --upload [dir...]      send sessions to R2 now (default: every session)
  meetrs --compress [dir...]    compress older sessions to FLAC
  meetrs --check                measure input levels to choose a silence threshold
  meetrs -h, --help             show this help
  meetrs -V, --version          show the version

files:
  ~/.meetrs/config.toml         settings, created on first run
  ~/.meetrs/recordings/         one directory per session
  ~/.meetrs/meetrs.db           search index (derived, rebuildable)

R2 uploads read their credentials from MEETRS_R2_ACCESS_KEY_ID and
MEETRS_R2_SECRET_ACCESS_KEY. `just run` and `just upload` load them from SOPS.
";

/// Runs meetrs with the process arguments.
///
/// # Errors
///
/// Returns an error when the command fails; `main` prints it and exits non-zero.
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Answered before anything else: no config file is created, no lock is taken,
    // no audio device is touched, so these work while a recording is running.
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("meetrs {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        // Without this, a mistyped flag, or a word such as `upload` with no dash,
        // would fall through to the recorder and start a session the user did not
        // ask for. Only the known flags may start anything.
        Some(arg) if !KNOWN_FLAGS.contains(&arg) => {
            anyhow::bail!("unknown option or command {arg}; run `meetrs --help` for the list");
        }
        _ => {}
    }

    // So ~/.meetrs/config.toml exists from the first run on, and so a malformed
    // file is reported before any setting is read. Subcommands below go through
    // here too, including --search, which is cheap and harmless.
    config::init()?;

    // Read-only queries don't touch the audio device, so they run without the
    // single-instance lock — you can search while a recording is in progress.
    match args.first().map(String::as_str) {
        Some("--search") => return search(&args[1..].join(" ")),
        Some("--reindex") => return reindex(),
        Some("--upload") => return upload_old(&args[1..]),
        _ => {}
    }

    // Before anything opens the audio device: TCC judges the *responsible*
    // process, which for a shell-launched program is the terminal, and terminals
    // have no NSAudioCaptureUsageDescription — so the tap is refused without a
    // prompt and the IOProc silently never runs. Re-exec so meetrs.app is the
    // subject instead. See src/tcc.rs. This replaces the process image, so it
    // has to happen before the lock and before the TUI.
    #[cfg(target_os = "macos")]
    if args.first().map(String::as_str) != Some("--compress") {
        match tcc::adopt_own_identity()? {
            tcc::Identity::Own => {}
            tcc::Identity::Unbundled => eprintln!(
                "meetrs: running outside meetrs.app, so system audio will be denied \
                 (the microphone still works). Install with `just install` and run \
                 the installed `meetrs`."
            ),
        }
    }

    // Held for the whole process. Two instances would fight over the same audio
    // device and interleave writes into the same recordings tree, so this covers
    // `--check` too — it opens capture as well. `--compress` takes it as well:
    // it deletes audio files, which must never happen under a live recording.
    let _lock = lock::acquire()?;

    if args.first().map(String::as_str) == Some("--compress") {
        return compress_old(&args[1..]);
    }

    // whisper.cpp and ggml log to stderr by default, which would scribble over
    // the TUI's alternate screen. This reroutes them into the `log` crate, and
    // since no `log` backend is enabled they go nowhere. Must happen before any
    // WhisperContext is created.
    meetrs_core::transcribe::install_logging_hooks();

    if std::env::args().any(|a| a == "--check") {
        return check();
    }

    // Model download progress goes to stderr before the TUI takes the screen,
    // so first-run progress is plain readable text.
    let mut downloading = false;
    let mut note = |n: Note| match n {
        Note::Info(msg) => {
            if std::mem::take(&mut downloading) {
                eprintln!();
            }
            println!("{msg}");
        }
        Note::Warning(msg) => {
            if std::mem::take(&mut downloading) {
                eprintln!();
            }
            eprintln!("meetrs: {msg}");
        }
        Note::Download { done, total } => {
            downloading = true;
            match done.saturating_mul(100).checked_div(total) {
                Some(pct) => eprint!("\rdownloading model… {pct}%"),
                // total==0 means the server sent no Content-Length.
                None => eprint!("\rdownloading model… {done} bytes"),
            }
        }
    };

    // Fails before touching the terminal, so errors are readable.
    let (recording, rx) = session::start(&mut note)?;
    if let Some(warning) = recording.warning {
        eprintln!("meetrs: {warning}");
        // The TUI clears the screen the instant it starts, so a warning printed
        // and immediately painted over is a warning nobody reads.
        std::thread::sleep(Duration::from_millis(2500));
    }

    let outcome = ui::run(&rx, &recording.dir, &recording.info, &recording.stop);

    // Always stop capture and the writer and join, even if the UI failed, so
    // the capture device is torn down and the current chunk closes. Periodic
    // upload errors are printed here, after the TUI has restored the terminal.
    let stopped = recording.stop(&mut note)?;

    // Restore the terminal before reporting anything.
    outcome?;
    let sessions = stopped.finish(&mut note)?;
    for session in &sessions {
        println!("{}", session.display());
    }
    Ok(())
}

/// `--compress [dir...]`: compress sessions recorded before this was automatic.
/// With no arguments it sweeps every session under `~/.meetrs/recordings`;
/// already-compressed sessions have no WAVs left and cost a directory listing.
///
/// Chunks that were never transcribed keep their WAVs — see `compress::run`.
fn compress_old(dirs: &[String]) -> Result<()> {
    let sessions: Vec<std::path::PathBuf> = if dirs.is_empty() {
        compress::sessions()?
    } else {
        dirs.iter().map(std::path::PathBuf::from).collect()
    };
    if sessions.is_empty() {
        println!("no recordings to compress");
        return Ok(());
    }

    let mut total = compress::Savings::default();
    for dir in &sessions {
        let mut warn = |msg: String| eprintln!("meetrs: {}: {msg}", dir.display());
        match compress::run(dir, &mut warn) {
            Ok(s) => {
                if s.files > 0 {
                    println!(
                        "{}: {} chunk(s), {:.1} MB → {:.1} MB ({:.0}% smaller)",
                        dir.display(),
                        s.files,
                        s.before as f64 / 1e6,
                        s.after as f64 / 1e6,
                        s.percent_saved()
                    );
                }
                total.files += s.files;
                total.before += s.before;
                total.after += s.after;
            }
            // One unreadable session must not abort the sweep.
            Err(e) => eprintln!("meetrs: {}: skipped: {e:#}", dir.display()),
        }
    }

    if total.files == 0 {
        println!(
            "nothing to compress ({} session(s) checked)",
            sessions.len()
        );
    } else {
        println!(
            "total: {} chunk(s) across {} session(s), {:.1} MB → {:.1} MB ({:.0}% smaller)",
            total.files,
            sessions.len(),
            total.before as f64 / 1e6,
            total.after as f64 / 1e6,
            total.percent_saved()
        );
    }
    Ok(())
}

/// `--upload [dir...]`: send session directories to R2 now, the same way the
/// recorder does during and after a run. With no arguments it sends every
/// session under `~/.meetrs/recordings`. Unlike recording, this is explicit, so
/// a missing setting is an error rather than a warning. Read-only on the local
/// files, so it takes no lock.
fn upload_old(dirs: &[String]) -> Result<()> {
    let cfg = &config::get().upload.r2;
    anyhow::ensure!(
        cfg.enabled,
        "upload.r2 is not enabled in {}",
        config::path()?.display()
    );
    let creds = r2::Credentials::from_env().context("R2 credentials are needed to upload")?;
    let uploader = r2::Uploader::new(session::r2_target(cfg), creds);

    let sessions: Vec<std::path::PathBuf> = if dirs.is_empty() {
        compress::sessions()?
    } else {
        dirs.iter().map(std::path::PathBuf::from).collect()
    };
    if sessions.is_empty() {
        println!("no sessions to upload");
        return Ok(());
    }
    println!(
        "uploading {} session(s) to r2://{}/{}",
        sessions.len(),
        cfg.bucket.as_deref().unwrap_or(""),
        cfg.prefix
    );

    // One session at a time so progress shows on a long backfill. The map is
    // shared across them, so a file that appears twice is still sent once.
    let mut sent = r2::Sent::new();
    let mut failures = 0usize;
    for (i, dir) in sessions.iter().enumerate() {
        let before = sent.len();
        let errors = uploader.upload_pass(std::slice::from_ref(dir), None, &mut sent, None);
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        println!(
            "[{}/{}] {}: {} file(s){}",
            i + 1,
            sessions.len(),
            name.unwrap_or_else(|| dir.display().to_string()),
            sent.len() - before,
            if errors.is_empty() {
                ""
            } else {
                " (with errors)"
            }
        );
        for e in &errors {
            eprintln!("meetrs: {e}");
        }
        failures += errors.len();
    }
    println!("sent {} file(s); {failures} error(s)", sent.len());
    anyhow::ensure!(
        failures == 0,
        "{failures} upload error(s); re-run to retry them"
    );
    Ok(())
}

/// `--search <fts5 query>`: full-text search across every transcript.
fn search(query: &str) -> Result<()> {
    if query.trim().is_empty() {
        anyhow::bail!(
            "usage: meetrs --search <query>\n\
             supports FTS5 syntax: \"exact phrase\", term1 OR term2, budget*, NEAR(a b)"
        );
    }
    let db = db::open()?;
    let hits = db.search(query, 50)?;
    if hits.is_empty() {
        println!("no matches for {query:?}");
        return Ok(());
    }
    for h in &hits {
        println!(
            "{}  {}  chunk-{:03} [{}]\n  {}\n  {}\n",
            h.started_at,
            fmt_hms(h.start_secs),
            h.chunk_index,
            transcribe::speaker_label(&h.leg, h.turn),
            h.snippet.replace('\n', " "),
            h.session_dir
        );
    }
    println!("{} match(es)", hits.len());
    Ok(())
}

/// `--reindex`: rebuild the SQLite index from the JSON on disk. The DB is a
/// derived artifact, so this is always safe — and it is the recovery path if the
/// DB is deleted, corrupted, or was unavailable while recording.
fn reindex() -> Result<()> {
    let mut db = db::open()?;
    let n = db.rebuild()?;
    println!("indexed {n} chunk(s)");
    Ok(())
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to >= 0; a duration in seconds fits u64"
)]
fn fmt_hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

// Why `--check` got no frames, once it has ruled out "no callbacks at all". The
// counters mean different things on each backend (see their IoStats docs).
#[cfg(target_os = "macos")]
const NO_FRAMES_SHAPE: &str = "every cycle was dropped because the device's buffer count disagreed with \
     the stream layout discovered at start()";
#[cfg(not(target_os = "macos"))]
const NO_FRAMES_SHAPE: &str = "every PipeWire callback was dropped as malformed: no buffer, no data \
     block, or a byte count that is not a whole number of frames";

#[cfg(target_os = "macos")]
const NO_FRAMES_EMPTY: &str = "the IOProc ran but every buffer was empty or null";
#[cfg(not(target_os = "macos"))]
const NO_FRAMES_EMPTY: &str = "every PipeWire callback delivered zero bytes";

#[cfg(target_os = "macos")]
const NO_FRAMES_OTHER: &str =
    "the IOProc ran and produced buffers, but nothing reached the ring buffer";
#[cfg(not(target_os = "macos"))]
const NO_FRAMES_OTHER: &str =
    "PipeWire callbacks ran and delivered data, but nothing reached the output ring";

/// `--check`: capture for a few seconds and report the negotiated layout plus
/// per-leg signal level, then exit. No TUI, so it runs without a tty.
///
/// This exists because Core Audio process taps have a documented failure mode
/// where the tap looks entirely healthy — correct timestamps, correct cadence —
/// and delivers pure silence. The only way to catch it is to look at the sample
/// values, and the TUI can't be driven from a script.
#[expect(
    clippy::too_many_lines,
    reason = "calibration report printed in order; splitting would scatter the output format"
)]
fn check() -> Result<()> {
    let opts = capture::Options::from_config(&config::get().audio);
    let (info, mut consumer) = capture::start(RING_SAMPLES, &opts)?;
    println!(
        "channels={} rate={} mic={:?} system={:?}",
        info.channels, info.sample_rate, info.mic_channels, info.system_channels
    );

    let ch = info.channels as usize;
    let (mut mic_sq, mut sys_sq, mut mic_peak, mut sys_peak, mut frames) =
        (0f64, 0f64, 0f32, 0f32, 0u64);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        while let Ok(chunk) = consumer.read_chunk(ch.min(consumer.slots())) {
            if chunk.len() < ch {
                break;
            }
            let (a, b) = chunk.as_slices();
            let frame: Vec<f32> = a.iter().chain(b.iter()).copied().collect();
            for (i, s) in frame.iter().enumerate().take(ch) {
                let i = u16::try_from(i).unwrap_or(u16::MAX);
                let v = s.abs();
                if i >= info.mic_channels.0 && i <= info.mic_channels.1 {
                    mic_sq += f64::from(s * s);
                    mic_peak = mic_peak.max(v);
                } else if i >= info.system_channels.0 && i <= info.system_channels.1 {
                    sys_sq += f64::from(s * s);
                    sys_peak = sys_peak.max(v);
                }
            }
            frames += 1;
            chunk.commit_all();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    capture::stop();

    if frames == 0 {
        // "Nothing arrived" has several very different causes that look the same
        // from here, so report which one it was instead of just the symptom.
        let io = capture::io_stats();
        let why = if io.calls == 0 {
            no_callbacks_hint()
        } else if io.shape_mismatch == io.calls {
            NO_FRAMES_SHAPE
        } else if io.empty == io.calls {
            NO_FRAMES_EMPTY
        } else {
            NO_FRAMES_OTHER
        };
        #[cfg(target_os = "macos")]
        anyhow::bail!(
            "no frames arrived at all — capture started but delivered nothing.\n\
             {why}.\n\
             ioproc calls={} shape-mismatch={} empty={} last mNumberBuffers={} (expected {}){}",
            io.calls,
            io.shape_mismatch,
            io.empty,
            io.last_n_buffers,
            io.expected_n_buffers,
            attribution_note(),
        );
        #[cfg(not(target_os = "macos"))]
        anyhow::bail!(
            "no frames arrived at all — capture started but delivered nothing.\n\
             {why}.\n\
             callbacks={} shape-mismatch={} empty={} last data blocks={} (expected {}){}",
            io.calls,
            io.shape_mismatch,
            io.empty,
            io.last_n_buffers,
            io.expected_n_buffers,
            attribution_note(),
        );
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "RMS of samples in [-1, 1] fits f32"
    )]
    let rms = |sq: f64, n: u64| (sq / n as f64).sqrt() as f32;
    println!(
        "frames={frames} dropped={}\nmic:    rms={:.6} peak={:.6}\nsystem: rms={:.6} peak={:.6}",
        capture::dropped_samples(),
        rms(mic_sq, frames),
        mic_peak,
        rms(sys_sq, frames),
        sys_peak
    );
    if !opts.system_audio {
        println!(
            "\nsystem audio is off in config.toml ([audio] system_audio = false), so its leg is zeros."
        );
    } else if sys_peak == 0.0 {
        // Three causes, cheapest first. Nothing playing is by far the most common
        // and is not a bug at all: the mic drives the cycles while the tap
        // contributes zero-filled buffers. A denied tap looks the same from here
        // (mic allowed, tap refused, because terminals carry
        // NSMicrophoneUsageDescription but not NSAudioCaptureUsageDescription),
        // and only once both are ruled out is this the Core Audio bug.
        #[cfg(target_os = "macos")]
        println!(
            "\nWARNING: system leg is bit-exact zero across {frames} frames.\n\
             Most likely nothing was playing — retry with audio playing, since a silent \
             system tap contributes zero-filled buffers while the mic keeps the cycles \
             running.\n\
             If audio *was* playing, the tap was refused while the mic was allowed; if TCC \
             attribution is correct too, this is the process-tap zero-samples bug — see \
             docs/research/rust-audio-macos.md in git history.{}",
            attribution_note()
        );
        #[cfg(not(target_os = "macos"))]
        println!(
            "\nWARNING: system leg is bit-exact zero across {frames} frames.\n\
             Most likely nothing was playing, which is not a fault: retry with audio \
             playing. The system leg is the default sink's monitor, which carries silence \
             while the sink plays nothing.\n\
             If audio *was* playing, the system leg is not bound to the output you are \
             listening to. Capture reads the default sink's monitor, bound once at start, \
             so run `wpctl status` to confirm the default sink is the device in use, and \
             restart meetrs after changing the default output."
        );
    }
    Ok(())
}

/// Why a capture delivered no callbacks at all, for `--check`.
#[cfg(target_os = "macos")]
fn no_callbacks_hint() -> &'static str {
    // Registration always passes a real serial dispatch queue and rejects
    // a null IOProc ID, so the macOS 26 nil-queue no-op is ruled out by
    // construction. Tap autostart is off, so the mic drives cycles even on
    // a silent machine; zero callbacks means the device never ran. If
    // autostart ever gets switched back on, a silent machine looks
    // exactly like this (coreaudiod logs `register_autostart_context`
    // and then never starts IO). Otherwise it is a TCC denial (see
    // src/tcc.rs), where AudioDeviceStart still returns noErr.
    // `/usr/bin/log` rather than `log`: zsh has a `log` builtin.
    "the IOProc was never invoked. Check whether the tap was denied with:\n  \
     /usr/bin/log show --last 2m --predicate 'process == \"coreaudiod\"' | grep -i tap\n  \
     \"Client is not granted access to the tap\" = denied"
}

/// Why a capture delivered no callbacks at all, for `--check`. PipeWire's
/// streams never started, so the usual cause is the daemon or its defaults.
#[cfg(not(target_os = "macos"))]
fn no_callbacks_hint() -> &'static str {
    "PipeWire delivered no callbacks to either stream. Check that the PipeWire \
     daemon is running and has a default audio sink and source: `wpctl status` \
     should list both under Audio, and `pw-cli info 0` should print the core."
}

/// Names the application TCC is actually asking about, when that is not meetrs.
/// Empty when we are our own subject, so it can be appended unconditionally.
#[cfg(target_os = "macos")]
fn attribution_note() -> String {
    match tcc::foreign_responsible_process() {
        Some((pid, path)) => format!(
            "\n\nTCC is attributing this process to {} (pid {}), not to meetrs, so that \
             application is the one being checked for permission — and it needs \
             NSAudioCaptureUsageDescription, which terminals do not ship. Run the \
             installed bundle (`just install`, then `meetrs`) so meetrs is its own subject.",
            path.display(),
            pid
        ),
        None => String::new(),
    }
}

/// No TCC attribution on this platform, so there is never a note to add.
#[cfg(not(target_os = "macos"))]
fn attribution_note() -> String {
    String::new()
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    /// On Linux, none of the user-facing `--check` text may name macOS machinery:
    /// there is no IOProc, no consent prompt and no System Settings pane here.
    #[test]
    fn linux_check_text_names_no_macos_machinery() {
        const MACOS_TERMS: &[&str] = &[
            "IOProc",
            "consent",
            "System Settings",
            "mNumberBuffers",
            "buffer count",
            "tap",
            "TCC",
        ];
        for msg in [
            super::NO_FRAMES_SHAPE,
            super::NO_FRAMES_EMPTY,
            super::NO_FRAMES_OTHER,
        ] {
            for term in MACOS_TERMS {
                assert!(!msg.contains(term), "{term:?} in linux text: {msg}");
            }
        }
    }
}

//! Command-line entry point: argument dispatch and the recording session.

#[cfg(target_os = "macos")]
use crate::tcc;
use crate::{capture, chunk, compress, config, db, lock, model, r2, transcribe, types, ui};
use anyhow::{Context, Result};
use std::sync::mpsc;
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

/// Ring buffer capacity in samples. At 48kHz × 4ch that is ~4 seconds of slack
/// between the realtime callback and the writer thread — generous, because the
/// cost of overrun is corrupt audio and the cost of the memory is 3MB.
const RING_SAMPLES: usize = SAMPLE_RATE_HINT * 4 * 4;
const SAMPLE_RATE_HINT: usize = 48_000;

/// Context for a failed `capture::start`. The macOS text is the original; the
/// Linux text points at the PipeWire daemon instead of TCC consent.
#[cfg(target_os = "macos")]
const CAPTURE_START_HINT: &str = "starting audio capture — if this is a permissions failure, see the README \
     section on TCC consent and codesigning";
#[cfg(not(target_os = "macos"))]
const CAPTURE_START_HINT: &str = "starting audio capture — if PipeWire is not running, or has no default \
     sink or source, see the README section on Linux";

#[expect(
    clippy::too_many_lines,
    reason = "flat CLI dispatch followed by session setup; reads top to bottom"
)]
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
    whisper_rs::install_logging_hooks();

    if std::env::args().any(|a| a == "--check") {
        return check();
    }

    // Built before anything is recorded. A missing credential only switches
    // uploads off, with a warning: the recording matters more than the copy.
    let uploader = uploader_from_config().map(std::sync::Arc::new);

    // Fail before touching the terminal, so errors are readable.
    let started = jiff::ZonedDateTime::now();
    let dir = types::session_dir(&started)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating session dir {}", dir.display()))?;

    // Fetch the model before the TUI takes the screen, so first-run download
    // progress is plain readable stdout rather than fighting the alternate
    // screen. Steady state is a checksum check and no network at all.
    let model = model::ensure(|done, total| {
        match done.saturating_mul(100).checked_div(total) {
            Some(pct) => eprint!("\rdownloading model… {pct}%"),
            // total==0 means the server sent no Content-Length.
            None => eprint!("\rdownloading model… {done} bytes"),
        }
    })
    .context("obtaining a Whisper model")?;
    eprintln!();

    // Create and migrate the index once, here, before any worker thread opens
    // it. Failing to index is not worth aborting a recording over, so this warns
    // rather than returning — but it warns to stdout, before the TUI exists.
    if let Err(e) = db::init() {
        eprintln!(
            "meetrs: search index unavailable ({e:#}); recording anyway, run --reindex later"
        );
    }

    let opts = capture::Options::from_config(&config::get().audio);
    let (info, mut consumer) = capture::start(RING_SAMPLES, &opts).context(CAPTURE_START_HINT)?;

    // Before the TUI takes the screen, while errors are still readable: confirm
    // this session will actually capture something. Non-destructive, so the
    // recording still starts at t=0.
    if let Err(e) = preflight(&mut consumer, info, opts.system_audio) {
        // Tear the aggregate device back down and take the session directory with
        // it: nothing was recorded, and a refused launch should not leave an empty
        // directory behind every time. `remove_dir` only removes it when empty, so
        // this can never discard audio.
        capture::stop();
        let _ = std::fs::remove_dir(&dir);
        return Err(e);
    }

    let (tx, rx) = mpsc::channel();
    // Chunks are queued here the moment they are fsynced, so transcription of
    // chunk 0 overlaps recording of chunk 1 rather than waiting for the session
    // to end.
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let stop = chunk::StopFlag::new();

    // Both worker threads report to the same UI channel.
    let asr_tx = tx.clone();

    let writer = {
        let dir = dir.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("meetrs-writer".into())
            .spawn(move || chunk::run(consumer, info, dir, tx, jobs_tx, stop))
            .context("spawning writer thread")?
    };

    let asr = std::thread::Builder::new()
        .name("meetrs-transcribe".into())
        .spawn(move || transcribe::run(jobs_rx, model, asr_tx))
        .context("spawning transcribe thread")?;

    // Periodic uploads of whatever has changed, so a crash loses at most one
    // interval. They run beside recording and never block it.
    let periodic = match &uploader {
        Some(u) => {
            let interval = Duration::from_secs(config::get().upload.r2.interval_secs);
            let root = types::recordings_dir()?;
            let since = dir
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            Some(r2::spawn_periodic(
                std::sync::Arc::clone(u),
                root,
                since,
                interval,
            )?)
        }
        None => None,
    };

    let outcome = ui::run(&rx, &dir, &info, &stop);

    // Always stop capture and the writer and join, even if the UI failed, so
    // the aggregate device is torn down and the current chunk closes.
    capture::stop();
    stop.stop();
    let write_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer thread panicked"))?;

    // Stop periodic uploads before anything is printed, so their errors can't
    // land on the TUI. The final pass below reuses what they already sent.
    let (periodic_errors, mut sent) = match periodic {
        Some(p) => {
            let r = p.finish();
            (r.errors, r.sent)
        }
        None => (Vec::new(), r2::Sent::new()),
    };
    for e in &periodic_errors {
        eprintln!("meetrs: upload during recording: {e}");
    }

    // Restore the terminal before reporting anything.
    outcome?;
    let summary = write_result?;

    // The writer has dropped its jobs sender by now, so the transcriber will
    // finish its queue and exit. Wait for it: the audio is already safe, but
    // silently discarding queued transcription would be a surprise. Recording
    // is the guarantee, transcription is best-effort — so a failure here is
    // reported, not propagated.
    println!(
        "{} chunk(s), {:.1}s total — finishing transcription…",
        summary.chunks,
        summary.total.as_secs_f32()
    );
    let transcribed_cleanly = match asr.join() {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            eprintln!("transcription ended early: {e:#}");
            false
        }
        Err(_) => {
            eprintln!("transcription thread panicked; audio is still intact");
            false
        }
    };

    // Compress only what has actually been transcribed. If transcription bailed
    // out, some chunk may still need its float WAV for a retry, so the audio
    // stays exactly as recorded.
    if transcribed_cleanly {
        for session in &summary.sessions {
            compress_session(session);
        }
    } else {
        eprintln!("skipping compression: chunks may still need re-transcribing");
    }

    // Upload whatever is on disk, whether or not transcription finished: the
    // audio is the part worth keeping off this machine.
    if let Some(uploader) = &uploader {
        upload_sessions(uploader, &summary.sessions, &mut sent);
    }

    for session in &summary.sessions {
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

/// The R2 uploader, if `upload.r2` is enabled in the config. Credentials come
/// from the environment. When they are missing, uploads are switched off with a
/// warning and recording goes ahead. Problems in the config file itself are
/// still fatal, since those are mistakes the user made in writing it.
fn uploader_from_config() -> Option<r2::Uploader> {
    let cfg = &config::get().upload.r2;
    if !cfg.enabled {
        return None;
    }
    let creds = match r2::Credentials::from_env() {
        Ok(creds) => creds,
        Err(e) => {
            eprintln!("meetrs: warning: R2 upload is off, recording without it ({e:#})");
            return None;
        }
    };
    Some(r2::Uploader::new(r2_target(cfg), creds))
}

fn r2_target(cfg: &config::R2Upload) -> r2::Target {
    r2::Target::new(
        cfg.account_id.as_deref().unwrap_or(""),
        cfg.bucket.as_deref().unwrap_or(""),
        &cfg.prefix,
    )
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
    let uploader = r2::Uploader::new(r2_target(cfg), creds);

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

/// Final upload after the recording and compression are done. Anything the
/// periodic passes already sent and that has not changed is skipped. What is
/// left is what changed afterwards: the compressed FLACs, and the transcript
/// after its last chunk. A failure is reported. The audio stays on disk.
fn upload_sessions(uploader: &r2::Uploader, sessions: &[std::path::PathBuf], sent: &mut r2::Sent) {
    let errors = uploader.upload_pass(sessions, None, sent, None);
    for e in &errors {
        eprintln!("meetrs: upload failed: {e}");
    }
    if errors.is_empty() && !sessions.is_empty() {
        println!(
            "uploaded {} session(s) to bucket {}",
            sessions.len(),
            uploader.target.bucket
        );
    }
}

/// Shrink the session's WAVs to FLAC. Recording and transcription are already
/// done and durable by this point, so nothing here is worth failing over — a
/// problem costs disk space, never audio.
fn compress_session(dir: &std::path::Path) {
    let mut warn = |msg: String| eprintln!("meetrs: {msg}");
    match compress::run(dir, &mut warn) {
        Ok(s) if s.files > 0 => println!(
            "compressed {} chunk(s) to FLAC: {:.1} MB → {:.1} MB ({:.0}% smaller)",
            s.files,
            s.before as f64 / 1e6,
            s.after as f64 / 1e6,
            s.percent_saved()
        ),
        Ok(_) => {}
        Err(e) => eprintln!("meetrs: compression skipped: {e:#}"),
    }
}

/// Small helper the UI uses to bound its redraw rate.
pub const FRAME: Duration = Duration::from_millis(50);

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
            crate::transcribe::speaker_label(&h.leg, h.turn),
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

/// How long the launch preflight watches the stream. Long enough to see audio
/// flowing, short enough not to feel like a stall when nothing is playing.
const PREFLIGHT_WINDOW: Duration = Duration::from_millis(1000);

/// What the opening moments of the stream looked like, per leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Opening {
    frames: usize,
    mic_signal: bool,
    system_signal: bool,
}

/// Classify interleaved samples by leg, counting a leg as live once any sample on
/// it is non-zero. Bit-exact zero is the signal here: a denied mic or a refused
/// tap both deliver *digital* silence, which a real microphone never does.
fn summarize<'a>(samples: impl Iterator<Item = &'a f32>, info: types::CaptureInfo) -> Opening {
    let channels = info.channels as usize;
    let mut opening = Opening {
        frames: 0,
        mic_signal: false,
        system_signal: false,
    };
    let mut count = 0usize;
    for (i, sample) in samples.enumerate() {
        count = i + 1;
        if *sample == 0.0 {
            continue;
        }
        let channel = u16::try_from(i % channels).unwrap_or(u16::MAX);
        if channel >= info.mic_channels.0 && channel <= info.mic_channels.1 {
            opening.mic_signal = true;
        } else if channel >= info.system_channels.0 && channel <= info.system_channels.1 {
            opening.system_signal = true;
        }
    }
    opening.frames = count / channels;
    opening
}

/// Watch the start of the stream *without consuming it*, so the recording still
/// contains everything from t=0. Returns as soon as both legs have shown signal,
/// or when the window closes.
fn observe_opening(
    consumer: &mut rtrb::Consumer<f32>,
    info: types::CaptureInfo,
    system_audio: bool,
) -> Opening {
    let channels = info.channels as usize;
    let deadline = std::time::Instant::now() + PREFLIGHT_WINDOW;
    let mut opening = Opening {
        frames: 0,
        mic_signal: false,
        system_signal: false,
    };
    while std::time::Instant::now() < deadline {
        let frames = consumer.slots() / channels;
        if frames > 0 {
            // Re-read from the same position every pass: a ReadChunk that is
            // dropped without commit()/commit_all() leaves the data in the ring,
            // so the writer thread still gets these samples (see tests).
            if let Ok(chunk) = consumer.read_chunk(frames * channels) {
                let (a, b) = chunk.as_slices();
                opening = summarize(a.iter().chain(b.iter()), info);
                // With system audio off its leg is zeros by design, so the mic
                // alone settles it.
                if opening.mic_signal && (opening.system_signal || !system_audio) {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    opening
}

/// Refuse to start a recording that is provably going to capture nothing, and
/// warn where the cause is genuinely ambiguous.
///
/// The aggregate is mic-driven (tap autostart is off, see capture.rs), so cycles
/// arrive whether or not anything is playing, and a quiet system tap shows up as
/// zero-filled system channels rather than as no callbacks at all. That is what
/// makes an empty first second provable rather than ambiguous.
fn preflight(
    consumer: &mut rtrb::Consumer<f32>,
    info: types::CaptureInfo,
    system_audio: bool,
) -> Result<()> {
    // The failure this exists to catch: with TCC attributing us to the terminal,
    // the tap is refused and the whole session is silence. Always fatal, and
    // cheap to check — no waiting on audio. See src/tcc.rs.
    #[cfg(target_os = "macos")]
    if let Some((pid, path)) = tcc::foreign_responsible_process() {
        anyhow::bail!(
            "TCC is attributing this process to {} (pid {}) rather than to meetrs, so \
             system audio will be refused and the recording would be silent.\n\
             Run the installed bundle (`just install`, then `meetrs`) so meetrs is its \
             own subject.",
            path.display(),
            pid
        );
    }

    let opening = observe_opening(consumer, info, system_audio);

    if let Some(warning) = judge(opening, system_audio)? {
        eprintln!("meetrs: {warning}");
        // The TUI clears the screen the instant it starts, so a warning printed
        // and immediately painted over is a warning nobody reads.
        std::thread::sleep(Duration::from_millis(2500));
    }
    Ok(())
}

// Platform wording for the opening checks. The macOS text is the original; the
// Linux text describes PipeWire (see the capture/linux.rs module docs), which has
// no consent prompts, no IOProc and no per-app tap.

#[cfg(target_os = "macos")]
const NO_AUDIO_FIRST_SECOND: &str = "no audio arrived in the first second, so this recording would contain \
     nothing.\n\
     The microphone drives capture even with nothing playing, so the audio device \
     never started or its consent was refused. Run `just check` to see why the \
     IOProc delivered nothing.";
#[cfg(not(target_os = "macos"))]
const NO_AUDIO_FIRST_SECOND: &str = "no audio arrived in the first second, so this recording would contain \
     nothing.\n\
     Both streams started, but PipeWire delivered no audio to either of them. Check that \
     the PipeWire daemon is running and that the default source and sink exist: \
     `wpctl status` lists both under Audio. Then run `just check`.";

#[cfg(target_os = "macos")]
const BOTH_LEGS_SILENT: &str = "capture is running but every sample on both legs is bit-exact zero, so this \
     recording would contain nothing.\n\
     A real microphone never delivers digital silence: consent was denied, or the \
     mic is muted. Check System Settings > Privacy & Security > Microphone and \
     Screen & System Audio Recording, then run `just check` with audio playing.";
#[cfg(not(target_os = "macos"))]
const BOTH_LEGS_SILENT: &str = "capture is running but every sample on both legs is bit-exact zero, so this \
     recording would contain nothing.\n\
     A live microphone does not produce digital silence, so the likely causes are that \
     the default source is muted or is not your microphone. Check `wpctl status` for the \
     default source and its mute state, then run `just check` with audio playing.";

#[cfg(target_os = "macos")]
const MIC_ONLY_SILENT: &str = "system audio is off and the microphone is bit-exact zero, so this recording \
     would contain nothing.\n\
     A real microphone never delivers digital silence: consent was denied, the mic is \
     muted, or the chosen input device is not a working microphone. Check System \
     Settings > Privacy & Security > Microphone and the input device in meetrs-gui's \
     settings.";
#[cfg(not(target_os = "macos"))]
const MIC_ONLY_SILENT: &str = "system audio is off and the microphone is bit-exact zero, so this recording \
     would contain nothing.\n\
     A live microphone does not produce digital silence, so the likely causes are that \
     the source is muted or is not your microphone. Check `wpctl status` and the input \
     device chosen in meetrs-gui's settings or config.toml.";

#[cfg(target_os = "macos")]
const MIC_SILENT_WARNING: &str = "the microphone leg is bit-exact zero while system audio flows — the mic is \
     muted or its consent was denied. System audio will still be recorded.";
#[cfg(not(target_os = "macos"))]
const MIC_SILENT_WARNING: &str = "the microphone leg is bit-exact zero while system audio flows — the default \
     source is muted or is not your microphone. System audio will still be recorded.";

#[cfg(target_os = "macos")]
const SYSTEM_SILENT_WARNING: &str = "system audio is bit-exact zero while the mic flows. Expected if nothing is \
     playing yet; otherwise the tap was refused.";
#[cfg(not(target_os = "macos"))]
const SYSTEM_SILENT_WARNING: &str = "system audio is bit-exact zero while the mic flows. Expected if nothing is \
     playing yet. Otherwise the output you hear is not the default sink, or the default \
     sink changed after start: meetrs stays bound to the sink that was default at start.";

/// What the opening of the stream means for the session: an error when it would
/// provably record nothing, a warning when a leg looks wrong, `None` when healthy.
/// With `system_audio` off the system leg is silent by design, so only the mic
/// is judged.
fn judge(opening: Opening, system_audio: bool) -> Result<Option<&'static str>> {
    // Fatal now that the mic drives capture: with tap autostart off, cycles run
    // whether or not anything is playing, so an empty first second is never the
    // benign "meeting hasn't started" case. It is a device that never ran.
    if opening.frames == 0 {
        anyhow::bail!(NO_AUDIO_FIRST_SECOND);
    }

    if !system_audio {
        if !opening.mic_signal {
            anyhow::bail!(MIC_ONLY_SILENT);
        }
        return Ok(None);
    }

    if !opening.mic_signal && !opening.system_signal {
        anyhow::bail!(BOTH_LEGS_SILENT);
    }

    Ok(if !opening.mic_signal {
        Some(MIC_SILENT_WARNING)
    } else if !opening.system_signal {
        Some(SYSTEM_SILENT_WARNING)
    } else {
        None
    })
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

#[cfg(test)]
mod tests {
    use super::{Opening, judge, summarize};
    use crate::types::CaptureInfo;

    /// 1 mic channel + 2 system channels, the layout this machine negotiates.
    fn info() -> CaptureInfo {
        CaptureInfo {
            channels: 3,
            sample_rate: 48_000,
            mic_channels: (0, 0),
            system_channels: (1, 2),
        }
    }

    #[test]
    fn digital_silence_shows_no_signal_on_either_leg() {
        let samples = [0.0f32; 3 * 10];
        assert_eq!(
            summarize(samples.iter(), info()),
            Opening {
                frames: 10,
                mic_signal: false,
                system_signal: false
            }
        );
    }

    #[test]
    fn a_live_mic_with_a_refused_tap_is_told_apart() {
        // channel 0 (mic) has signal, channels 1-2 (tap) are bit-exact zero:
        // exactly the shape a denied process tap produces.
        let samples: Vec<f32> = (0..10).flat_map(|_| [0.02, 0.0, 0.0]).collect();
        let opening = summarize(samples.iter(), info());
        assert_eq!(opening.frames, 10);
        assert!(opening.mic_signal);
        assert!(!opening.system_signal);
    }

    #[test]
    fn a_muted_mic_with_live_system_audio_is_told_apart() {
        let samples: Vec<f32> = (0..10).flat_map(|_| [0.0, -0.3, 0.4]).collect();
        let opening = summarize(samples.iter(), info());
        assert!(!opening.mic_signal);
        assert!(opening.system_signal);
    }

    #[test]
    fn a_partial_trailing_frame_is_not_counted() {
        // 3 whole frames plus one stray sample.
        let samples = [0.1f32; 3 * 3 + 1];
        assert_eq!(summarize(samples.iter(), info()).frames, 3);
    }

    /// The mic drives capture even with nothing playing (tap autostart is off),
    /// so a second with no frames at all means the device never ran. Starting the
    /// session anyway is how three empty recordings happened on 2026-10-08.
    #[test]
    fn no_frames_at_all_refuses_the_session() {
        let opening = Opening {
            frames: 0,
            mic_signal: false,
            system_signal: false,
        };
        assert!(judge(opening, true).is_err());
    }

    /// Nothing playing is the normal state before a meeting: the mic flows and
    /// the tap is zero-filled. That must start the session, not refuse it.
    #[test]
    fn a_live_mic_with_nothing_playing_still_starts() {
        let opening = Opening {
            frames: 48_000,
            mic_signal: true,
            system_signal: false,
        };
        assert!(matches!(judge(opening, true), Ok(Some(_))));
    }

    /// With system audio off its leg is zeros by design: a live mic starts with
    /// no warning, and a silent mic is a recording of nothing.
    #[test]
    fn with_system_audio_off_only_the_mic_is_judged() {
        let opening = |mic| Opening {
            frames: 48_000,
            mic_signal: mic,
            system_signal: false,
        };
        assert!(matches!(judge(opening(true), false), Ok(None)));
        assert!(judge(opening(false), false).is_err());
    }

    /// The preflight reads the ring buffer and deliberately does not commit, so
    /// that the writer thread still receives the opening samples. That only holds
    /// because an uncommitted `ReadChunk` leaves the data in place — if rtrb ever
    /// changed that, the recording would silently lose its first second.
    #[test]
    fn reading_a_chunk_without_committing_consumes_nothing() {
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(16);
        for i in 0..9 {
            producer.push(i as f32).unwrap();
        }
        assert_eq!(consumer.slots(), 9);

        {
            let chunk = consumer.read_chunk(9).unwrap();
            let (a, b) = chunk.as_slices();
            assert_eq!(a.iter().chain(b.iter()).count(), 9);
            // dropped here, uncommitted
        }
        assert_eq!(consumer.slots(), 9, "uncommitted read must not consume");

        // And committing still works afterwards, so the writer is unaffected.
        let chunk = consumer.read_chunk(9).unwrap();
        chunk.commit_all();
        assert_eq!(consumer.slots(), 0);
    }

    /// On Linux, none of the user-facing preflight text may name macOS machinery:
    /// there is no IOProc, no consent prompt and no System Settings pane here.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_preflight_text_names_no_macos_machinery() {
        const MACOS_TERMS: &[&str] = &[
            "IOProc",
            "consent",
            "System Settings",
            "mNumberBuffers",
            "buffer count",
            "tap",
            "TCC",
        ];
        let silent = |mic, system| Opening {
            frames: 48_000,
            mic_signal: mic,
            system_signal: system,
        };
        let mut messages = vec![
            judge(
                Opening {
                    frames: 0,
                    mic_signal: false,
                    system_signal: false,
                },
                true,
            )
            .unwrap_err()
            .to_string(),
            judge(silent(false, false), true).unwrap_err().to_string(),
            judge(silent(false, false), false).unwrap_err().to_string(),
        ];
        messages.extend(judge(silent(false, true), true).unwrap().map(str::to_owned));
        messages.extend(judge(silent(true, false), true).unwrap().map(str::to_owned));
        messages.extend(
            [
                super::NO_FRAMES_SHAPE,
                super::NO_FRAMES_EMPTY,
                super::NO_FRAMES_OTHER,
            ]
            .map(str::to_owned),
        );

        for msg in &messages {
            for term in MACOS_TERMS {
                assert!(!msg.contains(term), "{term:?} in linux text: {msg}");
            }
        }
    }
}

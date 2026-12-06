//! One recording session, independent of the front end that shows it.
//!
//! The terminal recorder and `meetrs-gui` drive the same three steps:
//!
//! 1. [`start`]: fetch the model, open the index, start capture, check the
//!    opening second, then spawn the writer, transcriber and uploader threads.
//! 2. Show the [`Status`] stream until the user stops.
//! 3. [`Recording::stop`], then [`Stopped::finish`]: close the last chunk, wait
//!    for transcription, compress, and upload.
//!
//! Neither step prints. Anything worth telling the user goes to the `Note`
//! callback, so the CLI can print it and the GUI can show it.
//!
//! Taking the single-instance lock, and on macOS the TCC identity check, stay
//! with the caller: the CLI holds the lock for its whole process, the GUI only
//! while a recording runs.

use crate::{capture, chunk, compress, config, db, model, r2, transcribe, types};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// Ring buffer capacity in samples. At 48kHz × 4ch that is ~4 seconds of slack
/// between the realtime callback and the writer thread — generous, because the
/// cost of overrun is corrupt audio and the cost of the memory is 3MB.
pub const RING_SAMPLES: usize = SAMPLE_RATE_HINT * 4 * 4;
const SAMPLE_RATE_HINT: usize = 48_000;

/// Context for a failed `capture::start`. The macOS text is the original; the
/// Linux text points at the PipeWire daemon instead of TCC consent.
#[cfg(target_os = "macos")]
pub const CAPTURE_START_HINT: &str = "starting audio capture — if this is a permissions failure, see the README \
     section on TCC consent and codesigning";
#[cfg(not(target_os = "macos"))]
pub const CAPTURE_START_HINT: &str = "starting audio capture — if PipeWire is not running, or has no default \
     sink or source, see the README section on Linux";

/// Something a session wants the user to know, outside the [`types::Status`]
/// stream.
#[derive(Debug, Clone)]
pub enum Note {
    /// Progress, results, where the files went.
    Info(String),
    /// A problem that did not stop the session.
    Warning(String),
    /// First-run model download. `total` is 0 when the server sent no length.
    Download { done: u64, total: u64 },
}

/// A running recording. Dropping it without [`Recording::stop`] leaves capture
/// running, so always stop it.
#[must_use = "a recording keeps capturing until stop() is called"]
pub struct Recording {
    /// The first session directory. Later ones appear as `SessionStarted`.
    pub dir: PathBuf,
    pub info: types::CaptureInfo,
    /// Set by the front end to end the recording; also set by `stop`.
    pub stop: chunk::StopFlag,
    /// Something odd about the opening second that did not stop the start,
    /// such as a muted mic. Worth showing before the session view takes over.
    pub warning: Option<&'static str>,
    writer: JoinHandle<Result<chunk::Summary>>,
    asr: JoinHandle<Result<()>>,
    uploader: Option<Arc<r2::Uploader>>,
    periodic: Option<r2::Periodic>,
}

/// Capture has stopped and the last chunk is closed. Transcription may still be
/// running.
#[must_use = "finish() waits for transcription, compresses and uploads"]
pub struct Stopped {
    write_result: Result<chunk::Summary>,
    asr: JoinHandle<Result<()>>,
    uploader: Option<Arc<r2::Uploader>>,
    sent: r2::Sent,
}

/// Start recording with the config in effect. Returns the recording and the
/// status stream its threads report to.
///
/// # Errors
///
/// Fails when the session directory, the model, or capture cannot be set up, or
/// when the opening second shows the recording would contain nothing.
pub fn start(note: &mut dyn FnMut(Note)) -> Result<(Recording, mpsc::Receiver<types::Status>)> {
    let cfg = config::get();

    // Built before anything is recorded. A missing credential only switches
    // uploads off, with a warning: the recording matters more than the copy.
    let uploader = uploader_from_config(note).map(Arc::new);

    let started = jiff::ZonedDateTime::now();
    let dir = types::session_dir(&started)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating session dir {}", dir.display()))?;

    // Steady state is a checksum check and no network at all.
    let model = model::ensure(|done, total| note(Note::Download { done, total }))
        .context("obtaining a Whisper model");
    let model = match model {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
    };

    // Create and migrate the index once, here, before any worker thread opens
    // it. Failing to index is not worth aborting a recording over.
    if let Err(e) = db::init() {
        note(Note::Warning(format!(
            "search index unavailable ({e:#}); recording anyway, run --reindex later"
        )));
    }

    let opts = capture::Options::from_config(&cfg.audio);
    let (info, mut consumer) = match capture::start(RING_SAMPLES, &opts) {
        Ok(started) => started,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(e.context(CAPTURE_START_HINT));
        }
    };

    // Confirm this session will actually capture something. Non-destructive, so
    // the recording still starts at t=0.
    let warning = match crate::cli::preflight(&mut consumer, info, opts.system_audio) {
        Ok(w) => w,
        Err(e) => {
            // Tear capture back down and take the session directory with it:
            // nothing was recorded. `remove_dir` only removes it when empty, so
            // this can never discard audio.
            capture::stop();
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
    };

    let (tx, rx) = mpsc::channel();
    // Chunks are queued here the moment they are fsynced, so transcription of
    // chunk 0 overlaps recording of chunk 1 rather than waiting for the session
    // to end.
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let stop = chunk::StopFlag::new();

    // Both worker threads report to the same status channel.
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
            let interval = Duration::from_secs(cfg.upload.r2.interval_secs);
            let root = types::recordings_dir()?;
            let since = dir
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            Some(r2::spawn_periodic(Arc::clone(u), root, since, interval)?)
        }
        None => None,
    };

    Ok((
        Recording {
            dir,
            info,
            stop,
            warning,
            writer,
            asr,
            uploader,
            periodic,
        },
        rx,
    ))
}

impl Recording {
    /// Stop capture, close the current chunk, and stop periodic uploads. Always
    /// call this, even when the front end failed, so the capture device is torn
    /// down and the last chunk is closed.
    ///
    /// # Errors
    ///
    /// Fails only when the writer thread panicked. A write error is kept for
    /// [`Stopped::finish`] to report.
    pub fn stop(self, note: &mut dyn FnMut(Note)) -> Result<Stopped> {
        capture::stop();
        self.stop.stop();
        let write_result = self
            .writer
            .join()
            .map_err(|_| anyhow::anyhow!("writer thread panicked"))?;

        // The final pass in `finish` reuses what these already sent.
        let sent = match self.periodic {
            Some(p) => {
                let r = p.finish();
                for e in &r.errors {
                    note(Note::Warning(format!("upload during recording: {e}")));
                }
                r.sent
            }
            None => r2::Sent::new(),
        };
        Ok(Stopped {
            write_result,
            asr: self.asr,
            uploader: self.uploader,
            sent,
        })
    }
}

impl Stopped {
    /// Wait for transcription, compress what was transcribed, and upload.
    /// Returns the session directories written.
    ///
    /// # Errors
    ///
    /// Fails when the writer failed. Transcription, compression and upload
    /// problems are notes: the audio is already safe on disk by then.
    pub fn finish(mut self, note: &mut dyn FnMut(Note)) -> Result<Vec<PathBuf>> {
        let summary = self.write_result?;

        // The writer has dropped its jobs sender by now, so the transcriber will
        // finish its queue and exit. Recording is the guarantee, transcription is
        // best-effort — so a failure here is reported, not propagated.
        note(Note::Info(format!(
            "{} chunk(s), {:.1}s total — finishing transcription…",
            summary.chunks,
            summary.total.as_secs_f32()
        )));
        let transcribed_cleanly = match self.asr.join() {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                note(Note::Warning(format!("transcription ended early: {e:#}")));
                false
            }
            Err(_) => {
                note(Note::Warning(
                    "transcription thread panicked; audio is still intact".into(),
                ));
                false
            }
        };

        // Compress only what has actually been transcribed. If transcription bailed
        // out, some chunk may still need its float WAV for a retry, so the audio
        // stays exactly as recorded.
        if transcribed_cleanly {
            for session in &summary.sessions {
                compress_session(session, note);
            }
        } else {
            note(Note::Warning(
                "skipping compression: chunks may still need re-transcribing".into(),
            ));
        }

        // Upload whatever is on disk, whether or not transcription finished: the
        // audio is the part worth keeping off this machine.
        if let Some(uploader) = &self.uploader {
            upload_sessions(uploader, &summary.sessions, &mut self.sent, note);
        }
        Ok(summary.sessions)
    }
}

/// The R2 uploader, if `upload.r2` is enabled in the config. Credentials come
/// from the environment. When they are missing, uploads are switched off with a
/// warning and recording goes ahead.
fn uploader_from_config(note: &mut dyn FnMut(Note)) -> Option<r2::Uploader> {
    let cfg = &config::get().upload.r2;
    if !cfg.enabled {
        return None;
    }
    let creds = match r2::Credentials::from_env() {
        Ok(creds) => creds,
        Err(e) => {
            note(Note::Warning(format!(
                "R2 upload is off, recording without it ({e:#})"
            )));
            return None;
        }
    };
    Some(r2::Uploader::new(r2_target(cfg), creds))
}

pub fn r2_target(cfg: &config::R2Upload) -> r2::Target {
    r2::Target::new(
        cfg.account_id.as_deref().unwrap_or(""),
        cfg.bucket.as_deref().unwrap_or(""),
        &cfg.prefix,
    )
}

/// Final upload after the recording and compression are done. Anything the
/// periodic passes already sent and that has not changed is skipped.
fn upload_sessions(
    uploader: &r2::Uploader,
    sessions: &[PathBuf],
    sent: &mut r2::Sent,
    note: &mut dyn FnMut(Note),
) {
    let errors = uploader.upload_pass(sessions, None, sent, None);
    for e in &errors {
        note(Note::Warning(format!("upload failed: {e}")));
    }
    if errors.is_empty() && !sessions.is_empty() {
        note(Note::Info(format!(
            "uploaded {} session(s) to bucket {}",
            sessions.len(),
            uploader.target.bucket
        )));
    }
}

/// Shrink the session's WAVs to FLAC. Recording and transcription are already
/// done and durable by this point, so nothing here is worth failing over — a
/// problem costs disk space, never audio.
fn compress_session(dir: &Path, note: &mut dyn FnMut(Note)) {
    let mut warn = |msg: String| note(Note::Warning(msg));
    let result = compress::run(dir, &mut warn);
    match result {
        Ok(s) if s.files > 0 => note(Note::Info(format!(
            "compressed {} chunk(s) to FLAC: {:.1} MB → {:.1} MB ({:.0}% smaller)",
            s.files,
            s.before as f64 / 1e6,
            s.after as f64 / 1e6,
            s.percent_saved()
        ))),
        Ok(_) => {}
        Err(e) => note(Note::Warning(format!("compression skipped: {e:#}"))),
    }
}

//! One recording session, independent of the front end that shows it.
//!
//! The terminal recorder and `meetrs-gui` drive the same three steps:
//!
//! 1. [`start`]: fetch the model, open the index, start capture, check the
//!    opening second, then spawn the writer, transcriber and uploader threads.
//! 2. Show the [`types::Status`] stream until the user stops.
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
    let warning = match preflight(&mut consumer, info, opts.system_audio) {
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
/// return a warning where the cause is genuinely ambiguous.
///
/// The aggregate is mic-driven (tap autostart is off, see capture.rs), so cycles
/// arrive whether or not anything is playing, and a quiet system tap shows up as
/// zero-filled system channels rather than as no callbacks at all. That is what
/// makes an empty first second provable rather than ambiguous.
fn preflight(
    consumer: &mut rtrb::Consumer<f32>,
    info: types::CaptureInfo,
    system_audio: bool,
) -> Result<Option<&'static str>> {
    // The failure this exists to catch: with TCC attributing us to the terminal,
    // the tap is refused and the whole session is silence. Always fatal, and
    // cheap to check — no waiting on audio. See src/tcc.rs.
    #[cfg(target_os = "macos")]
    if let Some((pid, path)) = crate::tcc::foreign_responsible_process() {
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
    judge(opening, system_audio)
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

        for msg in &messages {
            for term in MACOS_TERMS {
                assert!(!msg.contains(term), "{term:?} in linux text: {msg}");
            }
        }
    }
}

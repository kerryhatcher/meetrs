//! Worker thread: transcribes closed chunks with whisper.cpp (via whisper-rs) as
//! soon as they land, so transcription of chunk N overlaps recording of chunk N+1.
//!
//! CONTRACT (do not change):
//!   `pub fn run(rx: mpsc::Receiver<Job>, model: PathBuf, tx: mpsc::Sender<Status>) -> Result<()>`
//!
//! A job's session directory is the parent of its chunk file, so the worker
//! follows the writer across the midnight rollover without being told.

use crate::types::{Job, Status};
use anyhow::{Context, Result};
use crustytts_core::ProofingStage;
use crustytts_sentence::SentenceNormalizer;
use crustytts_spellcheck::SpellChecker;
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// Routes whisper.cpp and ggml logs through the `log` crate instead of stderr.
pub fn install_logging_hooks() {
    whisper_rs::install_logging_hooks();
}

const WHISPER_SAMPLE_RATE: u32 = 16_000;

/// Just the bits of `chunk.rs`'s `meta.json` this module cares about. Extra
/// fields (chunks, detector, ...) are ignored by serde rather than mirrored.
#[derive(Deserialize)]
struct SessionMeta {
    channels: u16,
    system_channels: (u16, u16),
    mic_channels: (u16, u16),
}

fn load_session_meta(dir: &Path) -> Result<SessionMeta> {
    let raw = std::fs::read_to_string(dir.join("meta.json")).context("reading meta.json")?;
    serde_json::from_str(&raw).context("parsing meta.json")
}

/// Downmix one leg (a stereo channel pair) of an interleaved buffer to mono by
/// averaging the pair. Pure function so it's testable without any audio I/O.
fn downmix_leg(interleaved: &[f32], channels: usize, leg: (u16, u16)) -> Result<Vec<f32>> {
    let (c0, c1) = (leg.0 as usize, leg.1 as usize);
    anyhow::ensure!(
        c0 < channels && c1 < channels,
        "leg channels ({c0}, {c1}) out of range for {channels}-channel audio"
    );
    let frames = interleaved.len() / channels;
    let mut out = Vec::with_capacity(frames);
    for f in 0..frames {
        let base = f * channels;
        out.push(f32::midpoint(
            interleaved[base + c0],
            interleaved[base + c1],
        ));
    }
    Ok(out)
}

/// Resample mono f32 audio from `from_rate` to 16kHz with a proper sinc filter
/// (aliasing here costs ASR accuracy, unlike the VAD's box-filter shortcut).
fn resample_to_whisper_rate(mono: &[f32], from_rate: u32) -> Result<Vec<f32>> {
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let ratio = f64::from(WHISPER_SAMPLE_RATE) / f64::from(from_rate);
    let mut resampler = Async::<f32>::new_sinc(
        ratio,
        1.0, // fixed ratio: never adjusted at runtime
        &SincInterpolationParameters::default(),
        1024,
        1, // mono
        FixedAsync::Input,
    )
    .context("constructing resampler")?;
    let input = InterleavedOwned::new_from(mono.to_vec(), 1, mono.len())
        .map_err(|e| anyhow::anyhow!("building resampler input buffer: {e}"))?;
    let output = resampler
        .process_all(&input, mono.len(), None)
        .context("resampling")?;
    Ok(output.take_data())
}

/// One transcribed segment, session-relative in time.
#[derive(Serialize, Clone)]
struct SegmentOut {
    leg: &'static str,
    start_secs: f64,
    end_secs: f64,
    text: String,
    no_speech_prob: f32,
    /// Chunk-local, per-leg speaker turn, 1-based. `None` when the model cannot
    /// diarize. Never compare across chunks or legs.
    turn: Option<u32>,
}

#[derive(Serialize)]
struct ChunkTranscript {
    index: u32,
    offset_secs: f64,
    audio_secs: f64,
    segments: Vec<SegmentOut>,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Session-relative start time for a chunk-local timestamp. Whisper's
/// centisecond timestamps are chunk-relative; `offset` is where the chunk
/// itself sits in the session.
fn session_relative_secs(offset: Duration, chunk_local_secs: f64) -> f64 {
    offset.as_secs_f64() + chunk_local_secs
}

/// How a segment's speaker is named in every output sink. `None` renders bare:
/// turn numbers are a claim, and we only make it when tinydiarize supplied one.
///
/// Turn numbers are chunk-local and per-leg — `system/T1` in chunk 3 is not the
/// same person as `system/T1` in chunk 4. Collapsing turns into stable speakers
/// needs embeddings and is deliberately out of scope here.
pub fn speaker_label(leg: &str, turn: Option<u32>) -> String {
    match turn {
        Some(n) => format!("{leg}/T{n}"),
        None => leg.to_string(),
    }
}

/// One segment exactly as whisper reported it, before filtering or numbering.
/// Exists so the numbering logic is a pure function over plain data —
/// `WhisperSegment` cannot be constructed outside whisper-rs, so testing
/// against it directly is impossible.
struct RawSegment {
    text: String,
    /// Whisper's chunk-relative timestamps, in centiseconds.
    start_cs: i64,
    end_cs: i64,
    no_speech_prob: f32,
    /// tinydiarize predicted a speaker change *after* this segment.
    turn_flag: bool,
}

/// Drops non-speech segments and assigns monotonic, chunk-local turn numbers.
///
/// Monotonic rather than alternating on purpose: tdrz only establishes that turn
/// N differs from turn N+1. Whether turn 3 returns to turn 1's speaker is
/// unknowable here, and `S1/S2` alternation would assert a two-speaker
/// conversation that is false in any larger meeting.
fn number_turns(
    raws: Vec<RawSegment>,
    leg: &'static str,
    offset: Duration,
    tdrz_available: bool,
) -> Vec<SegmentOut> {
    let mut out = Vec::with_capacity(raws.len());
    let mut turn = 1u32;
    for raw in raws {
        // Whisper emits bracketed non-speech markers for silence. One leg is
        // quiet in most chunks (nobody talks over the whole meeting), so without
        // this the transcript is mostly "[BLANK_AUDIO]".
        if !is_non_speech_marker(&raw.text) {
            out.push(SegmentOut {
                leg,
                start_secs: session_relative_secs(offset, raw.start_cs as f64 * 0.01),
                end_secs: session_relative_secs(offset, raw.end_cs as f64 * 0.01),
                text: raw.text,
                no_speech_prob: raw.no_speech_prob,
                turn: tdrz_available.then_some(turn),
            });
        }
        // Outside the filter: a boundary flagged on a dropped marker is still a
        // real boundary, and incrementing inside would silently lose it.
        if raw.turn_flag {
            turn += 1;
        }
    }
    out
}

/// Whether this model can emit tinydiarize speaker-turn tokens.
///
/// GGML files carry no capability metadata, and `tdrz_enable` on a model that
/// was never trained to emit token 50359 simply un-suppresses a token that then
/// never fires — every segment would land in T1, which is worse than admitting
/// we do not know. Keyed on the filename, same as whisper.cpp's own tooling.
fn model_supports_tdrz(model: &Path) -> bool {
    model
        .file_name()
        .is_some_and(|n| n.to_string_lossy().contains("tdrz"))
}

fn whisper_threads() -> i32 {
    // Leave at least one core for the audio callback + writer thread — an
    // overrun there is far worse than transcription running a bit slower.
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    i32::try_from(cores.saturating_sub(1).max(1)).unwrap_or(i32::MAX)
}

fn full_params(tdrz: bool) -> FullParams<'static, 'static> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 5 });
    params.set_n_threads(whisper_threads());
    params.set_language(Some("en"));
    params.set_translate(false);
    // Stops whisper.cpp suppressing token 50359 ([_SOLM_]) at -INFINITY, so a
    // trained tdrz model can emit it. Gated on `tdrz` rather than left on
    // unconditionally: on a non-tdrz model the token is untrained, so leaving it
    // un-suppressed just gives argmax one more way to pick an unintended token —
    // and if it ever wins, whisper.cpp closes the segment as a turn boundary,
    // fragmenting timestamps for a model that was never asked to diarize.
    params.set_tdrz_enable(tdrz);
    // These would corrupt the TUI by writing straight to stdout/stderr.
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params
}

/// Whether any sample is non-zero. Bit-exact zero is the test, as in the launch
/// preflight: a live input never delivers digital silence.
fn has_signal(mono: &[f32]) -> bool {
    mono.iter().any(|s| *s != 0.0)
}

/// Transcribe one mono 16kHz leg, returning session-relative segments.
fn transcribe_leg(
    ctx: &WhisperContext,
    mono_16k: &[f32],
    leg: &'static str,
    offset: Duration,
    tdrz_available: bool,
) -> Result<Vec<SegmentOut>> {
    // A leg that is bit-exact zero, such as the system leg with system audio
    // off, has nothing to transcribe, and whisper invents words on silence.
    if !has_signal(mono_16k) {
        return Ok(Vec::new());
    }
    let mut state = ctx.create_state().context("creating whisper state")?;
    state
        .full(full_params(tdrz_available), mono_16k)
        .context("running whisper full()")?;

    let n = state.full_n_segments();
    let mut raws = Vec::with_capacity(usize::try_from(n).unwrap_or(0));
    for i in 0..n {
        let Some(seg) = state.get_segment(i) else {
            continue;
        };
        raws.push(RawSegment {
            text: seg.to_str_lossy().unwrap_or_default().trim().to_string(),
            start_cs: seg.start_timestamp(),
            end_cs: seg.end_timestamp(),
            no_speech_prob: seg.no_speech_probability(),
            turn_flag: seg.next_segment_speaker_turn(),
        });
    }
    Ok(number_turns(raws, leg, offset, tdrz_available))
}

/// True for empty text and for whisper's bracketed/parenthesised non-speech
/// annotations: `[BLANK_AUDIO]`, `(silence)`, `[ Silence ]`, `[MUSIC]`, and so on.
fn is_non_speech_marker(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let inner = t
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .or_else(|| t.strip_prefix('(').and_then(|s| s.strip_suffix(')')));
    match inner {
        // Only treat a bracketed span as a marker if it's the entire segment and
        // has no sentence punctuation — real speech can contain parentheticals.
        Some(i) => !i.contains(['.', '?', '!']),
        None => false,
    }
}

/// Everything needed to append a chunk's transcript to the human-readable log.
struct Processed {
    segments: Vec<SegmentOut>,
    audio_secs: f64,
    words: usize,
}

fn process_job(
    ctx: &WhisperContext,
    job: &Job,
    meta: &SessionMeta,
    tdrz_available: bool,
) -> Result<Processed> {
    let mut reader = hound::WavReader::open(&job.path).context("opening chunk wav")?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let interleaved: Vec<f32> = reader
        .samples::<f32>()
        .collect::<std::result::Result<_, _>>()
        .context("reading wav samples")?;
    let total_frames = interleaved.len() / channels.max(1);
    let audio_secs = total_frames as f64 / f64::from(spec.sample_rate);

    let mic_mono = downmix_leg(&interleaved, meta.channels as usize, meta.mic_channels)?;
    let sys_mono = downmix_leg(&interleaved, meta.channels as usize, meta.system_channels)?;
    let mic_16k = resample_to_whisper_rate(&mic_mono, spec.sample_rate)?;
    let sys_16k = resample_to_whisper_rate(&sys_mono, spec.sample_rate)?;

    let mut segments = transcribe_leg(ctx, &mic_16k, "mic", job.offset, tdrz_available)?;
    segments.extend(transcribe_leg(
        ctx,
        &sys_16k,
        "system",
        job.offset,
        tdrz_available,
    )?);
    segments.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));

    let words = segments
        .iter()
        .map(|s| s.text.split_whitespace().count())
        .sum();
    Ok(Processed {
        segments,
        audio_secs,
        words,
    })
}

/// Human-readable polish for one segment: spelling first, then sentence
/// boundaries/capitalization. Order matters — the normalizer capitalizes
/// sentence starts, and a Capitalized word is treated as a name and skipped
/// by the spell checker.
fn polish(spell: &SpellChecker, sentences: &SentenceNormalizer, text: &str) -> String {
    sentences.proof(&spell.correct(text))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "segment times are seconds into a chunk, far inside i64 milliseconds"
)]
fn fmt_timestamp(secs: f64) -> String {
    let total_ms = (secs * 1000.0).round() as i64;
    let h = total_ms / 3_600_000;
    let m = (total_ms / 60_000) % 60;
    let s = (total_ms / 1000) % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// What the worker holds for the session it is currently transcribing.
struct SessionState {
    dir: PathBuf,
    meta: Option<SessionMeta>,
    transcript_md: String,
}

/// The state for `job`'s session, starting a fresh one when the job came from a
/// different directory than the last — the writer opens a new session at
/// midnight, and jobs arrive in order, so the old one is finished for good.
fn session_for<'a>(current: &'a mut Option<SessionState>, job: &Job) -> &'a mut SessionState {
    let dir = job
        .path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    if current.as_ref().is_some_and(|s| s.dir != dir) {
        *current = None;
    }
    current.get_or_insert_with(|| SessionState {
        dir,
        meta: None,
        transcript_md: String::new(),
    })
}

/// Loads the whisper model, preferring GPU acceleration when compiled in and
/// falling back to CPU if GPU initialization fails.
fn load_context(model: &Path) -> Result<(WhisperContext, Option<String>)> {
    let params = WhisperContextParameters::default();
    let use_gpu = params.use_gpu;
    match WhisperContext::new_with_params(model, params) {
        Ok(ctx) => Ok((ctx, None)),
        Err(gpu_err) if use_gpu => {
            let mut cpu_params = WhisperContextParameters::default();
            cpu_params.use_gpu(false);
            let ctx = WhisperContext::new_with_params(model, cpu_params).with_context(|| {
                format!("loading whisper model on CPU after GPU failure ({gpu_err})")
            })?;
            Ok((
                ctx,
                Some(format!(
                    "GPU transcription unavailable ({gpu_err}); falling back to CPU"
                )),
            ))
        }
        Err(err) => Err(err).context("loading whisper model"),
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    reason = "transcriber thread entry point: owns its channels and model path for the thread's lifetime"
)]
pub fn run(rx: Receiver<Job>, model: PathBuf, tx: Sender<Status>) -> Result<()> {
    // Own connection for this thread (WAL makes that safe). Best-effort: the
    // chunk-NNN.json files are authoritative, so a DB failure costs the index,
    // never a transcript. `meetrs --reindex` can repopulate.
    let mut db = match crate::db::open() {
        Ok(d) => Some(d),
        Err(e) => {
            let _ = tx.send(Status::Warning(format!(
                "db unavailable, not indexing: {e:#}"
            )));
            None
        }
    };

    // Whisper's segments are timestamp-bounded fragments, so short ones often
    // arrive uncapitalized and unpunctuated. This is deterministic and idempotent
    // — already-clean output passes through untouched.
    let sentences = SentenceNormalizer::new();

    // Whisper coins non-words when it mishears an onset ("Fox" -> "Thox"). The
    // embedded dictionary + edit distance fixes those; anything Capitalized is
    // left alone so names and jargon survive. Runs BEFORE the normalizer, which
    // capitalizes sentence starts and would otherwise hide a leading typo.
    let spell = SpellChecker::new();

    let (ctx, gpu_warning) = load_context(&model)?;
    if let Some(msg) = gpu_warning {
        let _ = tx.send(Status::Warning(msg));
    }

    // Once per session, not per chunk: MEETRS_MODEL is a real escape hatch and
    // pointing it at a non-tdrz model must degrade to unlabelled turns rather
    // than to a wrong T1 on every segment.
    let tdrz_available = model_supports_tdrz(&model);
    if !tdrz_available {
        let _ = tx.send(Status::Warning(format!(
            "{} cannot detect speaker turns; transcripts will have no T-numbers. \
             Unset {} to use the default tinydiarize model.",
            model.display(),
            crate::model::MODEL_ENV
        )));
    }

    let mut session: Option<SessionState> = None;
    let mut queue: VecDeque<Job> = VecDeque::new();

    loop {
        while let Ok(job) = rx.try_recv() {
            queue.push_back(job);
        }
        let job = match queue.pop_front() {
            Some(job) => job,
            None => match rx.recv() {
                Ok(job) => job,
                Err(_) => break, // sender gone, queue drained: done
            },
        };

        let _ = tx.send(Status::TranscribeStarted { index: job.index });
        let started = Instant::now();

        let state = session_for(&mut session, &job);
        let dir = state.dir.clone();
        let session_meta = match &state.meta {
            Some(m) => m,
            None => match load_session_meta(&dir) {
                Ok(m) => &*state.meta.insert(m),
                Err(e) => {
                    let _ = tx.send(Status::TranscribeFailed {
                        index: job.index,
                        err: format!("meta.json not ready: {e}"),
                    });
                    let _ = tx.send(Status::TranscribeBacklog {
                        pending: queue.len(),
                    });
                    continue;
                }
            },
        };

        match process_job(&ctx, &job, session_meta, tdrz_available) {
            Ok(processed) => {
                let took = started.elapsed();
                let chunk_json = ChunkTranscript {
                    index: job.index,
                    offset_secs: job.offset.as_secs_f64(),
                    audio_secs: processed.audio_secs,
                    segments: processed.segments.clone(),
                };
                let json_path = job
                    .path
                    .with_file_name(format!("chunk-{:03}.json", job.index));
                if let Err(e) = serde_json::to_vec_pretty(&chunk_json)
                    .context("serializing chunk json")
                    .and_then(|bytes| write_atomic(&json_path, &bytes))
                {
                    let _ = tx.send(Status::Warning(format!(
                        "chunk {} transcribed but JSON write failed: {e}",
                        job.index
                    )));
                }

                // Polish once per segment and reuse it for both sinks: the
                // markdown file and the live UI must never disagree.
                let mut lines = Vec::with_capacity(processed.segments.len());
                for seg in &processed.segments {
                    let ts = fmt_timestamp(seg.start_secs);
                    let who = speaker_label(seg.leg, seg.turn);
                    let text = polish(&spell, &sentences, &seg.text);
                    let _ = write!(state.transcript_md, "**[{ts}] {who}:** {text}\n\n");
                    lines.push(format!("[{ts}] {who}: {text}"));
                }
                if !lines.is_empty() {
                    let _ = tx.send(Status::Transcript {
                        index: job.index,
                        lines,
                    });
                }
                if let Err(e) =
                    write_atomic(&dir.join("transcript.md"), state.transcript_md.as_bytes())
                {
                    let _ = tx.send(Status::Warning(format!(
                        "transcript.md write failed after chunk {}: {e}",
                        job.index
                    )));
                }

                if let Some(db) = db.as_mut() {
                    let rows: Vec<crate::db::SegmentIn> = processed
                        .segments
                        .iter()
                        .map(|s| crate::db::SegmentIn {
                            leg: s.leg.to_string(),
                            start_secs: s.start_secs,
                            end_secs: s.end_secs,
                            text: s.text.clone(),
                            no_speech_prob: s.no_speech_prob,
                            turn: s.turn,
                        })
                        .collect();
                    if let Err(e) = db.record_segments(&dir, job.index, &rows) {
                        let _ = tx.send(Status::Warning(format!("db: {e:#}")));
                    }
                }

                let _ = tx.send(Status::TranscribeDone {
                    index: job.index,
                    took,
                    audio: Duration::from_secs_f64(processed.audio_secs),
                    words: processed.words,
                });
            }
            Err(e) => {
                if let Some(db) = db.as_mut()
                    && let Err(e2) = db.mark_chunk_failed(&dir, job.index, &e.to_string())
                {
                    let _ = tx.send(Status::Warning(format!("db: {e2:#}")));
                }
                let _ = tx.send(Status::TranscribeFailed {
                    index: job.index,
                    err: e.to_string(),
                });
            }
        }

        let _ = tx.send(Status::TranscribeBacklog {
            pending: queue.len(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_in(dir: &str, index: u32) -> Job {
        Job {
            path: PathBuf::from(dir).join(format!("chunk-{index:03}.wav")),
            index,
            offset: Duration::ZERO,
        }
    }

    #[test]
    fn session_state_carries_on_within_one_directory() {
        let mut current = None;
        session_for(&mut current, &job_in("/rec/day1", 0))
            .transcript_md
            .push_str("hello\n");
        let state = session_for(&mut current, &job_in("/rec/day1", 1));
        assert_eq!(state.transcript_md, "hello\n");
    }

    /// The writer rolls into a new directory at midnight; the first job from it
    /// must not inherit the previous day's transcript or channel map.
    #[test]
    fn session_state_resets_when_a_job_arrives_from_a_new_directory() {
        let mut current = None;
        session_for(&mut current, &job_in("/rec/day1", 7))
            .transcript_md
            .push_str("yesterday\n");
        let state = session_for(&mut current, &job_in("/rec/day2", 0));
        assert_eq!(state.dir, PathBuf::from("/rec/day2"));
        assert_eq!(state.transcript_md, "");
        assert!(state.meta.is_none());
    }

    #[test]
    fn downmix_leg_averages_the_right_pair() {
        // 3 channels, 2 frames: [c0,c1,c2, c0,c1,c2]
        let buf = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let leg = downmix_leg(&buf, 3, (0, 1)).unwrap();
        assert_eq!(leg, vec![1.5, 4.5]);
        let leg2 = downmix_leg(&buf, 3, (2, 2)).unwrap();
        assert_eq!(leg2, vec![3.0, 6.0]);
    }

    #[test]
    fn downmix_leg_rejects_out_of_range_channels() {
        let buf = vec![1.0, 2.0];
        assert!(downmix_leg(&buf, 2, (0, 5)).is_err());
    }

    #[test]
    fn resample_48k_to_16k_shrinks_by_three() {
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.01).sin()).collect();
        let out = resample_to_whisper_rate(&input, 48_000).unwrap();
        let expected = input.len() / 3;
        let diff = out.len().abs_diff(expected);
        assert!(diff < 8, "expected ~{expected} frames, got {}", out.len());
    }

    #[test]
    fn resample_empty_input_is_empty_output() {
        assert_eq!(
            resample_to_whisper_rate(&[], 48_000).unwrap(),
            Vec::<f32>::new()
        );
    }

    #[test]
    fn session_relative_secs_adds_offset() {
        let offset = Duration::from_secs_f64(12.5);
        assert!((session_relative_secs(offset, 1.25) - 13.75).abs() < 1e-9);
    }

    #[test]
    fn session_meta_parses_chunk_metadata() {
        let raw = r#"{
            "started": "2026-01-01T00:00:00Z",
            "sample_rate": 48000,
            "channels": 4,
            "system_channels": [0, 1],
            "mic_channels": [2, 3],
            "silence_threshold_rms": 0.02,
            "detector": "earshot",
            "chunks": []
        }"#;
        let meta: SessionMeta = serde_json::from_str(raw).unwrap();
        assert_eq!(meta.channels, 4);
        assert_eq!(meta.system_channels, (0, 1));
        assert_eq!(meta.mic_channels, (2, 3));
    }

    /// With system audio off its leg is written as bit-exact zeros. Whisper
    /// hallucinates "You." on pure silence, so a leg with no signal at all must
    /// never be transcribed (seen in meetrs-gui on 2026-12-06).
    #[test]
    fn a_leg_of_digital_silence_has_no_signal() {
        assert!(!has_signal(&vec![0.0; 16_000]));
        assert!(!has_signal(&[]));
        assert!(has_signal(&[0.0, 0.0, 1e-6, 0.0]));
        assert!(has_signal(&[-0.2]));
    }

    #[test]
    fn non_speech_markers_are_filtered() {
        for m in [
            "[BLANK_AUDIO]",
            "(silence)",
            "[ Silence ]",
            "[MUSIC]",
            "",
            "   ",
        ] {
            assert!(is_non_speech_marker(m), "should filter {m:?}");
        }
        // Real speech must survive, including legitimate parentheticals.
        for s in [
            "The quick brown fox.",
            "(laughs) that's the point.",
            "[inaudible] but we shipped it!",
            "hello",
        ] {
            assert!(!is_non_speech_marker(s), "should keep {s:?}");
        }
    }

    #[test]
    fn polish_fixes_typos_and_leaves_names_alone() {
        let spell = SpellChecker::new();
        let sentences = SentenceNormalizer::new();
        // Whisper-style non-word gets corrected, and the sentence is capitalized.
        assert_eq!(
            polish(&spell, &sentences, "we are recordng the meetng"),
            "We are recording the meeting."
        );
        // Ambiguous non-words are left alone rather than guessed at: "browm" is
        // one edit from both "brown" and "brow", so nothing is applied.
        assert_eq!(
            polish(&spell, &sentences, "the quick browm fox"),
            "The quick browm fox."
        );
        // Names and jargon are Capitalized, so they survive untouched.
        let kept = polish(&spell, &sentences, "Kerry shipped meetrs today");
        assert!(kept.contains("Kerry"), "{kept}");
        assert!(kept.contains("meetrs"), "{kept}");
    }

    #[test]
    fn fmt_timestamp_formats_hh_mm_ss() {
        assert_eq!(fmt_timestamp(0.0), "00:00:00");
        assert_eq!(fmt_timestamp(65.4), "00:01:05");
        assert_eq!(fmt_timestamp(3661.0), "01:01:01");
    }

    #[test]
    fn speaker_label_appends_the_turn_when_known() {
        assert_eq!(speaker_label("system", Some(3)), "system/T3");
        assert_eq!(speaker_label("mic", Some(1)), "mic/T1");
    }

    #[test]
    fn speaker_label_is_bare_when_the_turn_is_unknown() {
        // None means "this model cannot diarize" or "recorded before turns
        // existed". Rendering T1 there would assert something we do not know.
        assert_eq!(speaker_label("system", None), "system");
        assert_eq!(speaker_label("mic", None), "mic");
    }

    fn raw(text: &str, start_cs: i64, turn_flag: bool) -> RawSegment {
        RawSegment {
            text: text.into(),
            start_cs,
            end_cs: start_cs + 100,
            no_speech_prob: 0.01,
            turn_flag,
        }
    }

    fn turns(out: &[SegmentOut]) -> Vec<Option<u32>> {
        out.iter().map(|s| s.turn).collect()
    }

    #[test]
    fn number_turns_with_no_flags_puts_everything_in_turn_one() {
        let raws = vec![
            raw("one", 0, false),
            raw("two", 100, false),
            raw("three", 200, false),
        ];
        let out = number_turns(raws, "system", Duration::ZERO, true);
        assert_eq!(turns(&out), vec![Some(1), Some(1), Some(1)]);
    }

    #[test]
    fn number_turns_increments_after_the_flagged_segment_not_before() {
        // tdrz flags "a change happens AFTER this segment", so the flagged
        // segment itself still belongs to the outgoing turn.
        let raws = vec![
            raw("a", 0, true),
            raw("b", 100, false),
            raw("c", 200, false),
        ];
        let out = number_turns(raws, "system", Duration::ZERO, true);
        assert_eq!(turns(&out), vec![Some(1), Some(2), Some(2)]);
    }

    #[test]
    fn a_turn_flagged_on_a_filtered_segment_still_advances_the_counter() {
        // Regression guard. A pause between two speakers is exactly where a
        // non-speech marker and a turn change coincide. Incrementing inside the
        // filter would swallow the boundary and merge two speakers into T1.
        let raws = vec![
            raw("before", 0, false),
            raw("[BLANK_AUDIO]", 100, true),
            raw("after", 200, false),
        ];
        let out = number_turns(raws, "system", Duration::ZERO, true);
        assert_eq!(out.len(), 2, "the marker segment must not be emitted");
        assert_eq!(turns(&out), vec![Some(1), Some(2)]);
    }

    #[test]
    fn a_flag_on_the_final_segment_creates_no_phantom_turn() {
        let raws = vec![raw("a", 0, false), raw("b", 100, true)];
        let out = number_turns(raws, "system", Duration::ZERO, true);
        assert_eq!(out.len(), 2);
        assert_eq!(turns(&out), vec![Some(1), Some(1)]);
    }

    #[test]
    fn turns_are_none_when_the_model_cannot_diarize() {
        let raws = vec![raw("a", 0, true), raw("b", 100, false)];
        let out = number_turns(raws, "system", Duration::ZERO, false);
        assert_eq!(turns(&out), vec![None, None]);
    }

    #[test]
    fn number_turns_on_empty_input_is_empty() {
        assert!(number_turns(Vec::new(), "mic", Duration::ZERO, true).is_empty());
    }

    #[test]
    fn tdrz_support_is_detected_from_the_model_filename() {
        // There is no API to ask a GGML model whether it was trained to emit the
        // turn token, so the filename is the only signal — which is exactly what
        // whisper.cpp's own download tooling keys on.
        assert!(model_supports_tdrz(Path::new(
            "/Users/x/.meetrs/models/ggml-small.en-tdrz.bin"
        )));
        assert!(!model_supports_tdrz(Path::new(
            "/Users/x/.meetrs/models/ggml-base.en-q5_1.bin"
        )));
    }

    #[test]
    fn tdrz_detection_ignores_directories_above_the_file() {
        // A user whose model cache happens to sit under a "tdrz" directory must
        // not get turn labels from a model that cannot produce them.
        assert!(!model_supports_tdrz(Path::new("/tdrz/ggml-base.en.bin")));
    }

    #[test]
    fn number_turns_makes_timestamps_session_relative() {
        // 250 centiseconds = 2.5s into a chunk that starts 60s into the session.
        let out = number_turns(
            vec![raw("a", 250, false)],
            "mic",
            Duration::from_secs(60),
            true,
        );
        assert_eq!(out[0].start_secs, 62.5);
        assert_eq!(out[0].end_secs, 63.5);
        assert_eq!(out[0].leg, "mic");
    }

    /// Not run by `cargo test`: needs the 465 MiB model and gitignored fixture
    /// audio. Run it deliberately:
    ///   `cargo test --release fixture_chunk -- --ignored --nocapture`
    /// The assertions catch wiring bugs; the printed transcript is for a human
    /// to judge whether the turn boundaries land in sensible places.
    #[test]
    #[ignore = "needs the tdrz model and gitignored fixture audio"]
    fn fixture_chunk_gets_monotonic_turn_labels() {
        let dir = PathBuf::from("fixtures/2026-08-12T15-53-14");
        assert!(
            dir.join("meta.json").is_file(),
            "fixtures missing; see the spec for which chunks to copy"
        );
        let meta = load_session_meta(&dir).unwrap();
        let model = crate::model::ensure(|_, _| {}).unwrap();
        let tdrz = model_supports_tdrz(&model);
        assert!(tdrz, "expected a tdrz model, got {}", model.display());

        let ctx =
            WhisperContext::new_with_params(&model, WhisperContextParameters::default()).unwrap();

        // chunk-106's system leg is the genuine remote multi-speaker case tdrz
        // targets ("What we need to do..." / "No." / "Yes." / "Yeah." / ...).
        // chunk-209's mic leg is genuine in-person dialogue. chunk-139 is a
        // deliberate negative control: base.en confirms its system leg is one
        // person delivering an uninterrupted monologue, so T1-for-the-whole-
        // chunk there is *correct* behaviour, not a detector failure — proving
        // tdrz doesn't invent turns where nobody else speaks. Its distinct-turn
        // count is printed but not asserted: asserting exactly 1 would be
        // brittle against ordinary model/threading variation, and the
        // negative-control's value is in the observed number, not a hard check.
        let cases: [(u32, Option<(&str, u32)>); 3] = [
            (106, Some(("system", 2))),
            (139, None),
            (209, Some(("mic", 2))),
        ];

        for (index, min_turns_on) in cases {
            let job = Job {
                path: dir.join(format!("chunk-{index:03}.wav")),
                index,
                offset: Duration::ZERO,
            };
            let processed = process_job(&ctx, &job, &meta, tdrz).unwrap();
            println!("\n=== chunk-{index:03} ===");
            for seg in &processed.segments {
                println!(
                    "[{}] {}: {}",
                    fmt_timestamp(seg.start_secs),
                    speaker_label(seg.leg, seg.turn),
                    seg.text
                );
            }
            assert!(
                !processed.segments.is_empty(),
                "chunk-{index:03} produced no segments"
            );

            // Per leg, not across the whole chunk: process_job sorts segments by
            // start_secs, and the two legs number independently, so an
            // interleaved sequence legitimately reads mic/T4 then system/T1.
            for leg in ["mic", "system"] {
                let mut last: Option<u32> = None;
                let mut distinct: std::collections::HashSet<u32> = std::collections::HashSet::new();
                for seg in processed.segments.iter().filter(|s| s.leg == leg) {
                    let turn = seg.turn.expect("a tdrz model must number every turn");
                    assert!(turn >= 1, "turns are 1-based, got {turn}");
                    if let Some(prev) = last {
                        assert!(
                            turn >= prev,
                            "{leg} turns went backwards: {prev} then {turn}"
                        );
                    }
                    last = Some(turn);
                    distinct.insert(turn);
                }
                println!(
                    "chunk-{index:03} {leg}: {} distinct turn(s)",
                    distinct.len()
                );
                if let Some((want_leg, want_min)) = min_turns_on
                    && want_leg == leg
                {
                    assert!(
                        u32::try_from(distinct.len()).unwrap_or(u32::MAX) >= want_min,
                        "chunk-{index:03} {leg} expected >= {want_min} distinct turns, got {}",
                        distinct.len()
                    );
                }
            }
        }
    }

    /// Not run by `cargo test`. Times the same `transcribe_leg` path the worker
    /// uses on a clip the caller supplies, transcribing it as both legs the way
    /// `process_job` does for a stereo chunk:
    /// ```text
    /// MEETRS_MODEL=/path/ggml-small.en-tdrz.bin MEETRS_BENCH_WAV=/path/clip.wav \
    /// MEETRS_BENCH_OUT=/path/transcript.txt cargo test --release \
    ///   bench_whisper_clip -- --ignored --nocapture
    /// ```
    /// The WAV must be 16-bit mono 16 kHz. RTF is wall time over clip duration
    /// for one full pass, which is what the worker pays per chunk.
    #[test]
    #[ignore = "benchmark: needs a model and a WAV named by MEETRS_BENCH_WAV"]
    fn bench_whisper_clip() {
        let wav = std::env::var("MEETRS_BENCH_WAV").expect("set MEETRS_BENCH_WAV");
        let runs: usize = std::env::var("MEETRS_BENCH_RUNS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let model = crate::model::ensure(|_, _| {}).unwrap();

        let mut reader = hound::WavReader::open(&wav).unwrap();
        let spec = reader.spec();
        assert_eq!((spec.channels, spec.sample_rate), (1, 16_000));
        let samples: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect();
        let audio_secs = samples.len() as f64 / 16_000.0;

        let load = Instant::now();
        let ctx =
            WhisperContext::new_with_params(&model, WhisperContextParameters::default()).unwrap();
        println!(
            "BENCH model_load={:.3}s threads={} audio={audio_secs:.2}s",
            load.elapsed().as_secs_f64(),
            whisper_threads()
        );

        let tdrz = model_supports_tdrz(&model);
        let mut transcript = String::new();
        for run in 1..=runs {
            let started = Instant::now();
            let mic = transcribe_leg(&ctx, &samples, "mic", Duration::ZERO, tdrz).unwrap();
            let sys = transcribe_leg(&ctx, &samples, "system", Duration::ZERO, tdrz).unwrap();
            let wall = started.elapsed().as_secs_f64();
            println!(
                "BENCH run={run} wall={wall:.3}s rtf={:.4} segments_mic={} segments_sys={}",
                wall / audio_secs,
                mic.len(),
                sys.len()
            );
            transcript = mic
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
        }
        if let Ok(out) = std::env::var("MEETRS_BENCH_OUT") {
            std::fs::write(&out, &transcript).unwrap();
        }
        println!("BENCH transcript: {transcript}");
    }
}

#[cfg(test)]
mod proptests {
    use super::{fmt_timestamp, resample_to_whisper_rate};
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Never panics, whatever whisper reports (negative, huge, NaN).
        #[test]
        fn fmt_timestamp_never_panics(secs in proptest::num::f64::ANY) {
            let _ = fmt_timestamp(secs);
        }

        /// 48 kHz in gives one third as many samples out, within a few samples.
        #[test]
        fn resample_length_tracks_the_rate(n in 0usize..20_000) {
            let out = resample_to_whisper_rate(&vec![0.0; n], 48_000).unwrap();
            prop_assert!(out.len().abs_diff(n / 3) <= 3, "{} -> {}", n, out.len());
        }
    }
}

//! Shared contracts between the capture, chunk, and ui modules.
//!
//! This file is the interface agreement. Changing anything here means changing
//! all three consumers, so don't.

use std::path::PathBuf;
use std::time::Duration;

/// Every stage runs at this rate. The aggregate device is configured to it and
/// the WAV headers declare it. If the hardware refuses, capture fails loudly
/// rather than silently resampling.
pub const SAMPLE_RATE: u32 = 48_000;

/// Close the current chunk after this much continuous below-threshold audio.
/// A natural conversational pause, not an inter-word gap.
pub const SILENCE_TO_CUT: Duration = Duration::from_secs(2);

/// Default for `max_chunk_secs` in config.toml. Force a cut after this much
/// continuous speech, so a monologue still bounds crash loss.
pub const DEFAULT_MAX_CHUNK: Duration = Duration::from_secs(150);

/// Default for `max_chunk_bytes` in config.toml. The largest a chunk's WAV may
/// grow. The writer cuts before passing it, so the chunk and the FLAC made from
/// it stay under 99 MB, and the uploader will not send a larger file. The planned
/// upload backend rejects anything bigger.
pub const DEFAULT_MAX_CHUNK_BYTES: u64 = 99_000_000;

/// Force a cut after this much continuous speech. Config `max_chunk_secs`, else
/// `DEFAULT_MAX_CHUNK`.
pub fn max_chunk() -> Duration {
    crate::config::get()
        .max_chunk_secs
        .map_or(DEFAULT_MAX_CHUNK, Duration::from_secs_f64)
}

/// The size limit for a chunk's WAV, and for any file the uploader sends. Config
/// `max_chunk_bytes`, else `DEFAULT_MAX_CHUNK_BYTES`.
pub fn max_chunk_bytes() -> u64 {
    crate::config::get()
        .max_chunk_bytes
        .unwrap_or(DEFAULT_MAX_CHUNK_BYTES)
}

/// Below this RMS (linear, not dB) a block counts as silence.
///
/// This has to sit above your room's noise floor and below speech, and that gap
/// is hardware-specific: a measured ambient floor of 0.0105 RMS on the author's
/// MacBook mic defeated the original 0.004 default entirely — every chunk stayed
/// open forever because the room alone read as sound. Run `meetrs --check` to
/// measure yours; it prints per-leg RMS with no audio playing.
pub const DEFAULT_SILENCE_RMS: f32 = 0.02;

/// Env var to override the silence threshold without a rebuild.
///
/// ponytail: env var rather than a CLI flag because the threshold has to reach
/// the writer thread, and a flag would mean threading it through `chunk::run`'s
/// signature. Promote it to a real flag if anything else ever needs configuring.
pub const SILENCE_RMS_ENV: &str = "MEETRS_SILENCE_RMS";

/// RMS-fallback silence threshold (see `DEFAULT_SILENCE_RMS`; normal chunking
/// uses the VAD and does not read this). Precedence: `MEETRS_SILENCE_RMS`, then
/// `silence_rms` in `~/.meetrs/config.toml`, then `DEFAULT_SILENCE_RMS`. A malformed env value is
/// ignored rather than fatal, since a typo in an env var should not stop a
/// recording that is about to start. The config file is validated at startup,
/// so a bad value there never gets this far.
pub fn silence_threshold() -> f32 {
    std::env::var(SILENCE_RMS_ENV)
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| *v > 0.0 && v.is_finite())
        .or(crate::config::get().silence_rms)
        .unwrap_or(DEFAULT_SILENCE_RMS)
}

/// This much time with no speech on either leg ends the session; the next
/// speech starts a new one. Measured on the wall clock, so a laptop that slept
/// through the gap counts too.
pub const IDLE_ROLLOVER: Duration = Duration::from_mins(30);

/// A chunk shorter than this is discarded rather than written — a stray cough
/// between two long pauses isn't worth a file.
pub const MIN_CHUNK: Duration = Duration::from_millis(750);

/// What the capture backend negotiated with the hardware. Returned once at
/// startup; the sample stream's shape does not change afterward.
#[derive(Debug, Clone, Copy)]
pub struct CaptureInfo {
    /// Total interleaved channels arriving from the aggregate device.
    pub channels: u16,
    pub sample_rate: u32,
    /// Which interleaved channel indices carry system/output audio.
    pub system_channels: (u16, u16),
    /// Which interleaved channel indices carry the microphone.
    pub mic_channels: (u16, u16),
}

/// Progress reported from the recording thread to the UI. Send-only, lossy by
/// design: the UI dropping a Level update is fine, so the channel never blocks
/// the writer.
///
// Several fields are written by the writer thread and not (yet) read by the UI —
// they exist so the recording side reports its full state rather than only what
// today's screen happens to draw, and they all show up in `{:?}` when debugging.
#[derive(Debug, Clone)]
pub enum Status {
    /// Emitted ~20x/sec for the meters.
    Level {
        system_rms: f32,
        system_peak: f32,
        mic_rms: f32,
        mic_peak: f32,
    },
    /// A new chunk file was opened.
    ChunkOpened { path: PathBuf, index: u32 },
    /// A chunk was closed and fsynced. This is the durability signal.
    ChunkClosed {
        path: PathBuf,
        index: u32,
        duration: Duration,
        bytes: u64,
    },
    /// A chunk was closed and then discarded for being under `MIN_CHUNK`.
    ChunkDiscarded { index: u32, duration: Duration },
    /// Silence-detector state changed. Drives the "listening / paused" indicator.
    Silence { in_silence: bool },
    /// The ring buffer overflowed — the writer could not keep up and samples
    /// were lost. Surfaced prominently because it means corrupt output.
    Overrun { dropped_samples: u64 },
    /// Non-fatal problem worth showing.
    Warning(String),
    /// A new session began (after midnight or a long quiet stretch): everything
    /// from here on is written to `dir`. Chunk numbering and offsets restart
    /// from zero.
    SessionStarted { dir: PathBuf },
    /// No speech for `IDLE_ROLLOVER`: the session is over and the next speech
    /// starts a new one. Audio is still being listened to, just not written.
    SessionIdle,
    /// Recording has stopped and all files are flushed.
    Finished { total_chunks: u32, total: Duration },

    /// Transcription of a chunk began.
    TranscribeStarted { index: u32 },
    /// Transcription finished. `took` vs the chunk's audio duration is the
    /// realtime factor, which is what tells you whether transcription can keep
    /// up with recording.
    TranscribeDone {
        index: u32,
        took: Duration,
        audio: Duration,
        words: usize,
    },
    /// Polished transcript lines for one chunk, already formatted for display
    /// (`[hh:mm:ss] leg: text`). Sent alongside `TranscribeDone` so the UI can
    /// stream the words themselves, not just the throughput stats.
    Transcript { index: u32, lines: Vec<String> },
    /// Transcription failed for one chunk. Never fatal — the audio is already
    /// safely on disk, which is the guarantee that matters.
    TranscribeFailed { index: u32, err: String },
    /// Chunks closed but not yet transcribed. Non-zero and growing means
    /// transcription is falling behind recording.
    TranscribeBacklog { pending: usize },
}

/// A closed chunk handed to the transcription worker. Sent as soon as the chunk
/// is fsynced, so transcription of chunk 0 overlaps recording of chunk 1.
#[derive(Debug, Clone)]
pub struct Job {
    pub path: PathBuf,
    pub index: u32,
    /// Offset of this chunk from session start, so transcript timestamps can be
    /// made session-relative rather than chunk-relative.
    pub offset: Duration,
}

/// Where the Whisper model is cached: `~/.meetrs/models/`.
pub fn models_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("HOME is not set; cannot locate ~/.meetrs"))?;
    Ok(PathBuf::from(home).join(".meetrs").join("models"))
}

/// Where every session lives: `~/.meetrs/recordings/`.
pub fn recordings_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("HOME is not set; cannot locate ~/.meetrs"))?;
    Ok(PathBuf::from(home).join(".meetrs").join("recordings"))
}

/// Local midnight on `date`. A zone whose clocks skip midnight (a DST gap)
/// resolves to the first instant that exists after it.
fn local_midnight(date: jiff::civil::Date) -> jiff::ZonedDateTime {
    midnight_in(date, jiff::tz::TimeZone::system())
}

fn midnight_in(date: jiff::civil::Date, tz: jiff::tz::TimeZone) -> jiff::ZonedDateTime {
    // Fails only at the edge of jiff's range (year 9999); saturate there.
    date.to_zoned_datetime(tz.clone())
        .and_then(|z| z.start_of_day())
        .unwrap_or_else(|_| jiff::Timestamp::MAX.to_zoned_datetime(tz))
}

/// The first local midnight strictly after `t`. A recording still going after
/// this moment starts a new session at its next speech, so each calendar day is
/// logged on its own.
pub fn next_midnight(t: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    local_midnight(
        // Fails only on jiff's last day (9999-12-31); saturate there.
        t.date().tomorrow().unwrap_or(jiff::civil::Date::MAX),
    )
}

/// RFC 3339 with a numeric offset, e.g. `2026-01-15T12:30:00-05:00`, and
/// fractional seconds only when nonzero. This is the form stored in `meta.json`
/// and the index, so it must not pick up jiff's `[Zone/Name]` suffix.
pub fn rfc3339(t: &jiff::ZonedDateTime) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string()
}

/// The same form for an instant, always at offset `+00:00`.
pub fn rfc3339_utc(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S%.f+00:00").to_string()
}

/// Where a session's files live: `~/.meetrs/recordings/<rfc3339-ish timestamp>/`.
pub fn session_dir(started: &jiff::ZonedDateTime) -> anyhow::Result<PathBuf> {
    Ok(recordings_dir()?.join(started.strftime("%Y-%m-%dT%H-%M-%S").to_string()))
}

/// Floor of the level meters in dBFS.
pub const FLOOR_DB: f32 = -60.0;

/// Converts a linear RMS sample level to dBFS, clamped to [`FLOOR_DB`].
#[must_use]
pub fn to_dbfs(rms: f32) -> f32 {
    if rms <= 0.0 {
        FLOOR_DB
    } else {
        (20.0 * rms.log10()).max(FLOOR_DB)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn midnight_math_saturates_at_the_end_of_time_instead_of_panicking() {
        let tz = jiff::tz::TimeZone::UTC;
        let last = jiff::Timestamp::MAX.to_zoned_datetime(tz.clone());
        // 9999-12-31 has no tomorrow; this used to be an expect().
        let next = next_midnight(&last);
        assert!(next.date() >= last.date());
        let m = midnight_in(jiff::civil::Date::MAX, tz);
        assert_eq!(m.date().year(), 9999);
    }
    use super::*;
    use jiff::{civil::date, tz::TimeZone};

    fn at(h: i8, m: i8, s: i8) -> jiff::ZonedDateTime {
        date(2026, 1, 15)
            .at(h, m, s, 0)
            .to_zoned_datetime(TimeZone::system())
            .unwrap()
    }

    fn next_day_midnight() -> jiff::ZonedDateTime {
        date(2026, 1, 16)
            .at(0, 0, 0, 0)
            .to_zoned_datetime(TimeZone::system())
            .unwrap()
    }

    #[test]
    fn midnight_skipped_by_dst_resolves_to_the_first_instant_after_the_gap() {
        // Sao Paulo skipped 2018-11-04 00:00 -> 01:00.
        let tz = TimeZone::get("America/Sao_Paulo").unwrap();
        let m = midnight_in(date(2018, 11, 4), tz);
        assert_eq!(m.datetime(), date(2018, 11, 4).at(1, 0, 0, 0));
    }

    #[test]
    fn rfc3339_has_a_numeric_offset_and_no_zone_name() {
        let t = date(2026, 1, 15)
            .at(12, 30, 0, 0)
            .to_zoned_datetime(TimeZone::get("America/New_York").unwrap())
            .unwrap();
        assert_eq!(rfc3339(&t), "2026-01-15T12:30:00-05:00");
        let frac = date(2026, 1, 15)
            .at(12, 30, 0, 250_000_000)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap();
        assert_eq!(rfc3339(&frac), "2026-01-15T12:30:00.25+00:00");
        assert_eq!(
            rfc3339_utc(frac.timestamp()),
            "2026-01-15T12:30:00.25+00:00"
        );
    }

    #[test]
    fn next_midnight_from_midday_is_the_coming_midnight() {
        assert_eq!(next_midnight(&at(12, 30, 0)), next_day_midnight());
    }

    #[test]
    fn next_midnight_one_second_early_is_one_second_away() {
        assert_eq!(next_midnight(&at(23, 59, 59)), next_day_midnight());
    }

    /// A session that starts exactly at 00:00:00 must not roll over instantly.
    #[test]
    fn next_midnight_is_strictly_after_midnight_itself() {
        assert_eq!(next_midnight(&at(0, 0, 0)), next_day_midnight());
    }
}

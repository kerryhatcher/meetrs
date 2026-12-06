//! User configuration at `~/.meetrs/config.toml`.
//!
//! Created with commented-out defaults on first run. A user's own edits are
//! never overwritten. Every key is optional: an unset key falls back to the
//! compiled-in default in `types`. Environment variables still win over the
//! file, so `MEETRS_SILENCE_RMS=0.03 meetrs` works without editing anything.
//!
//! The terminal recorder and `meetrs-gui` share this one file. The GUI's
//! settings screen writes it through [`save`], which edits the existing
//! document in place, so the comments and layout the user wrote survive.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// RMS (linear, not dB) below which a block counts as silence, used only by
    /// the RMS fallback that runs when the VAD fails to initialize. Normal
    /// chunking is driven by the VAD and ignores this. See
    /// `types::DEFAULT_SILENCE_RMS`.
    pub silence_rms: Option<f32>,
    /// Seconds of continuous speech before a chunk is closed. Default 150.
    /// See `types::max_chunk`.
    pub max_chunk_secs: Option<f64>,
    /// The largest a chunk's WAV may grow, in bytes, and the largest file the
    /// uploader sends. Default 99,000,000. See `types::max_chunk_bytes`.
    pub max_chunk_bytes: Option<u64>,
    #[serde(default)]
    pub audio: Audio,
    #[serde(default)]
    pub upload: Upload,
}

/// Which inputs a recording captures.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    /// The microphone to record, by the backend's stable id: the PipeWire node
    /// name on Linux, the Core Audio device UID on macOS. Unset (or empty)
    /// means the system default input, resolved when recording starts.
    pub input_device: Option<String>,
    /// Record system audio (what plays through the speakers) beside the mic.
    /// When false, the system channels are written as silence, so the file
    /// layout and everything downstream stay the same.
    #[serde(default = "default_true")]
    pub system_audio: bool,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            input_device: None,
            system_audio: true,
        }
    }
}

impl Audio {
    /// The configured input device, with an empty string read as "default".
    pub fn input_device(&self) -> Option<&str> {
        self.input_device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    #[serde(default)]
    pub r2: R2Upload,
}

/// Upload finished sessions to a Cloudflare R2 bucket. Credentials are never
/// read from this file; see `r2::Credentials::from_env`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct R2Upload {
    /// Off unless set. Nothing else in this section is checked when it is off.
    #[serde(default)]
    pub enabled: bool,
    pub account_id: Option<String>,
    pub bucket: Option<String>,
    /// Key prefix inside the bucket, e.g. `meetings/`. Empty means the bucket root.
    #[serde(default)]
    pub prefix: String,
    /// Seconds between uploads of whatever changed while recording. A crash
    /// loses at most this much. Must be at least 30.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
}

impl Default for R2Upload {
    fn default() -> Self {
        Self {
            enabled: false,
            account_id: None,
            bucket: None,
            prefix: String::new(),
            interval_secs: default_interval_secs(),
        }
    }
}

fn default_interval_secs() -> u64 {
    300
}

/// Smallest `max_chunk_secs` allowed. Shorter chunks would cut speech mid-word.
const MIN_MAX_CHUNK_SECS: f64 = 10.0;
/// Largest `max_chunk_secs` allowed: a day. Larger values overflow the Duration
/// conversion, and no recording needs a single chunk that long.
const MAX_MAX_CHUNK_SECS: f64 = 86_400.0;
/// Smallest `max_chunk_bytes` allowed. It has to hold more than the one second
/// of frames the chunker keeps back, so the limit is never reached by silence alone.
const MIN_MAX_CHUNK_BYTES: u64 = 10_000_000;

/// The chunk-length key, as written to a new file or added to an existing one.
const MAX_CHUNK_SECS_BLOCK: &str = "\
# How long a recording chunk may run, in seconds of continuous speech, before it
# is closed. A chunk also closes after 2 seconds of silence, so this only limits
# unbroken speech. Minimum 10.
max_chunk_secs = 150
";

/// The chunk-size key, as written to a new file or added to an existing one.
const MAX_CHUNK_BYTES_BLOCK: &str = "\
# The largest a chunk's WAV may grow, in bytes. A chunk is closed before it would
# pass this. Uploads also refuse any file over it. 99 MB keeps files under the
# planned backend's limit. Minimum 10000000.
max_chunk_bytes = 99000000
";

/// What gets written on first run. The chunk limits are live keys so their
/// defaults are visible. Everything else is commented out, so the built-in
/// values stay in effect until the user opts in.
const TEMPLATE: &str = "\
# meetrs configuration.
#
# Created on first run. Edit freely. meetrs reads it at startup and only adds the
# two chunk-limit keys below when they are missing. Environment variables such as
# MEETRS_SILENCE_RMS override these values. A commented-out key falls back to its
# built-in default.

# How long a recording chunk may run, in seconds of continuous speech, before it
# is closed. A chunk also closes after 2 seconds of silence, so this only limits
# unbroken speech. Minimum 10.
max_chunk_secs = 150

# The largest a chunk's WAV may grow, in bytes. A chunk is closed before it would
# pass this. Uploads also refuse any file over it. 99 MB keeps files under the
# planned backend's limit. Minimum 10000000.
max_chunk_bytes = 99000000

# Below this RMS (linear, not dB) a block counts as silence. This only applies
# when the voice-activity detector fails to load and meetrs falls back to a
# plain volume threshold. Normal operation ignores it.
# silence_rms = 0.02

# Upload recordings to a Cloudflare R2 bucket. Every interval_secs, whatever
# changed is sent, and a final pass runs when recording stops. Keys look like
# <prefix><session>/<file>. The access key goes in the environment, never in
# this file:
#   MEETRS_R2_ACCESS_KEY_ID, MEETRS_R2_SECRET_ACCESS_KEY
# [upload.r2]
# enabled = false
# account_id = \"<your Cloudflare account id>\"
# bucket = \"<bucket name>\"
# prefix = \"\"
# interval_secs = 300

# Which inputs to record. meetrs-gui sets these from its Settings screen.
# input_device picks the microphone: the PipeWire node name on Linux, or the
# Core Audio device UID on macOS. Leave it unset for the system default input.
# system_audio = false records the microphone only: the system channels are
# written as silence.
# [audio]
# input_device = \"<device id>\"
# system_audio = true
";

/// The config in effect. Each value is leaked on purpose: [`get`] hands out
/// `&'static` references that worker threads keep for a whole recording, and a
/// new value is only installed at startup or when the GUI saves its settings, so
/// the leak is a few hundred bytes per save.
static CONFIG: RwLock<Option<&'static Config>> = RwLock::new(None);

fn install(cfg: Config) -> &'static Config {
    let cfg: &'static Config = Box::leak(Box::new(cfg));
    *CONFIG.write().unwrap_or_else(PoisonError::into_inner) = Some(cfg);
    cfg
}

/// `~/.meetrs/config.toml`.
pub fn path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set; cannot locate ~/.meetrs")?;
    Ok(PathBuf::from(home).join(".meetrs").join("config.toml"))
}

/// Load the config for this process, creating the file first if it is missing.
/// Call once at startup, before anything reads a setting. A malformed file is an
/// error rather than a silent fallback: the user wrote it and should hear about a
/// typo before a recording runs on the wrong threshold.
pub fn init() -> Result<()> {
    let path = path()?;
    if !path.exists() {
        // The file used to be config.yaml. It is no longer read, so say so
        // instead of silently ignoring the user's settings.
        if path.with_file_name("config.yaml").exists() {
            eprintln!(
                "meetrs: note: ~/.meetrs/config.yaml is no longer read; move its settings to config.toml"
            );
        }
    }
    install(load_or_create(&path)?);
    Ok(())
}

/// The loaded config, or defaults if `init` was never called (for example in
/// tests, or for a subcommand that runs before startup). A recording reads this
/// as it starts, so a save takes effect from the next recording on.
pub fn get() -> &'static Config {
    let current = *CONFIG.read().unwrap_or_else(PoisonError::into_inner);
    current.unwrap_or_else(|| install(Config::default()))
}

/// Write `cfg` to `~/.meetrs/config.toml` and make it the config in effect.
///
/// The existing file is edited in place, so comments, key order and keys this
/// function does not manage are kept. The result is validated with the same
/// rules as a load before anything is written, so a value the recorder would
/// refuse is never saved.
///
/// # Errors
///
/// Fails when the file cannot be read or parsed as TOML, when a value is out of
/// range, or when the write fails.
#[cfg_attr(
    not(feature = "gui"),
    expect(dead_code, reason = "only meetrs-gui writes the config")
)]
pub fn save(cfg: &Config) -> Result<()> {
    let path = path()?;
    let saved = save_at(&path, cfg)?;
    install(saved);
    Ok(())
}

fn save_at(path: &Path, cfg: &Config) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => TEMPLATE.to_owned(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let updated = render(&text, cfg).with_context(|| format!("updating {}", path.display()))?;
    let parsed = parse(&updated, path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    write_atomic(path, &updated)?;
    Ok(parsed)
}

/// `text` with every key `cfg` manages set to `cfg`'s value. An unset optional
/// value removes its key, so the built-in default applies again.
fn render(text: &str, cfg: &Config) -> Result<String> {
    use toml_edit::{DocumentMut, Item};

    let mut doc: DocumentMut = text.parse().context("the file is not valid TOML")?;
    let mut orphaned = String::new();
    let root = doc.as_table_mut();

    // The chunk limits are always written, at their defaults when unset, the
    // same as `add_missing_keys` does on load: they stay visible in the file.
    set(
        root,
        "max_chunk_secs",
        secs_value(
            cfg.max_chunk_secs
                .unwrap_or(crate::types::DEFAULT_MAX_CHUNK.as_secs_f64()),
        ),
    );
    let bytes = cfg
        .max_chunk_bytes
        .unwrap_or(crate::types::DEFAULT_MAX_CHUNK_BYTES);
    set(
        root,
        "max_chunk_bytes",
        i64::try_from(bytes).unwrap_or(i64::MAX).into(),
    );
    orphaned += &set_opt(
        root,
        "silence_rms",
        cfg.silence_rms
            .map(|r| toml_edit::Value::from(f32_as_f64(r))),
    );

    // [audio] is written only once it differs from the defaults, or when the
    // file already has it, so saving untouched settings adds no new table.
    if root.contains_key("audio") || cfg.audio != Audio::default() {
        let audio = table(root, "audio")?;
        let _ = set_opt(
            audio,
            "input_device",
            cfg.audio.input_device().map(toml_edit::Value::from),
        );
        set(audio, "system_audio", cfg.audio.system_audio.into());
    }

    // [upload.r2] follows the same rule.
    let has_r2 = root
        .get("upload")
        .and_then(Item::as_table_like)
        .is_some_and(|t| t.contains_key("r2"));
    if has_r2 || cfg.upload.r2 != R2Upload::default() {
        let upload = table(root, "upload")?;
        // `[upload.r2]` alone, not an empty `[upload]` header above it.
        if upload.is_empty() {
            upload.set_implicit(true);
        }
        let r2 = table(upload, "r2")?;
        let r2cfg = &cfg.upload.r2;
        set(r2, "enabled", r2cfg.enabled.into());
        let _ = set_opt(
            r2,
            "account_id",
            r2cfg
                .account_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(toml_edit::Value::from),
        );
        let _ = set_opt(
            r2,
            "bucket",
            r2cfg
                .bucket
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(toml_edit::Value::from),
        );
        set(r2, "prefix", r2cfg.prefix.as_str().into());
        set(
            r2,
            "interval_secs",
            i64::try_from(r2cfg.interval_secs)
                .unwrap_or(i64::MAX)
                .into(),
        );
    }

    // Comments above a removed top-level key with no key after it to carry
    // them go to the end of the file, rather than being lost.
    if !orphaned.is_empty() {
        let trailing = doc.trailing().as_str().unwrap_or("").to_owned();
        doc.set_trailing(format!("{trailing}{orphaned}"));
    }
    Ok(doc.to_string())
}

/// `0.03f32` as `0.03`, not as the `0.029999999329447746` a plain widening gives.
/// The shortest decimal that round-trips the f32 is also a valid f64.
fn f32_as_f64(v: f32) -> f64 {
    v.to_string().parse().unwrap_or(f64::from(v))
}

/// Whole seconds are written as an integer (`150`, as in the template), other
/// values as a float.
#[expect(
    clippy::cast_possible_truncation,
    reason = "only taken when the value is a whole number within i64 range"
)]
fn secs_value(secs: f64) -> toml_edit::Value {
    if secs.fract() == 0.0 && secs.abs() < 9.0e15 {
        toml_edit::Value::from(secs as i64)
    } else {
        toml_edit::Value::from(secs)
    }
}

/// The sub-table `key` of `parent`, created if missing. An existing key that is
/// not a table is an error rather than something to overwrite.
fn table<'a>(parent: &'a mut toml_edit::Table, key: &str) -> Result<&'a mut toml_edit::Table> {
    let item = parent
        .entry(key)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    item.as_table_mut()
        .with_context(|| format!("`{key}` is not a table"))
}

/// Set `key` to `value`, keeping the comments around an existing key.
fn set(table: &mut toml_edit::Table, key: &str, value: toml_edit::Value) {
    match table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = value;
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert(key, toml_edit::value(value));
        }
    }
}

/// Set `key`, or remove it when `value` is `None`. A removed key's leading
/// comments move to the key after it, since `toml_edit` stores the comment block
/// above a key as part of that key. Returns the comments that had no key after
/// them to move to.
fn set_opt(table: &mut toml_edit::Table, key: &str, value: Option<toml_edit::Value>) -> String {
    let Some(value) = value else {
        return remove_keeping_comments(table, key);
    };
    set(table, key, value);
    String::new()
}

fn remove_keeping_comments(table: &mut toml_edit::Table, key: &str) -> String {
    let prefix = table
        .key(key)
        .and_then(|k| k.leaf_decor().prefix())
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_owned();
    let next = table
        .iter()
        .map(|(k, _)| k.to_owned())
        .skip_while(|k| k != key)
        .nth(1);
    table.remove(key);
    if prefix.trim().is_empty() {
        return String::new();
    }
    match next.as_deref().and_then(|n| table.key_mut(n)) {
        Some(mut next) => {
            let decor = next.leaf_decor_mut();
            let own = decor
                .prefix()
                .and_then(|p| p.as_str())
                .unwrap_or("")
                .to_owned();
            decor.set_prefix(format!("{prefix}{own}"));
            String::new()
        }
        None => prefix,
    }
}

/// Read `path`, writing the template there first if it does not exist.
fn load_or_create(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let cfg = parse(&text, path)?;
            Ok(add_missing_keys(path, &text, cfg))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            create_template(path)?;
            Ok(Config::default())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Add the chunk-limit keys the file does not define, at their defaults, so the
/// user can see the options and what they are set to. The keys go at the top
/// level, before the first `[table]` header, because TOML would otherwise file
/// them under that table. The edited text is parsed before anything is written,
/// so a file that would not load is left untouched.
fn add_missing_keys(path: &Path, text: &str, cfg: Config) -> Config {
    let mut add = String::new();
    if !defines_key(text, "max_chunk_secs") {
        add.push_str(MAX_CHUNK_SECS_BLOCK);
    }
    if !defines_key(text, "max_chunk_bytes") {
        if !add.is_empty() {
            add.push('\n');
        }
        add.push_str(MAX_CHUNK_BYTES_BLOCK);
    }
    if add.is_empty() {
        return cfg;
    }

    let combined = insert_top_level(text, &add);
    let Ok(updated) = parse(&combined, path) else {
        eprintln!(
            "meetrs: warning: could not add chunk settings to {}: the file would not parse after the edit",
            path.display()
        );
        return cfg;
    };

    match write_atomic(path, &combined) {
        Ok(()) => updated,
        // Read-only or in use: meetrs still runs, with the same values in effect.
        Err(e) => {
            eprintln!(
                "meetrs: warning: could not add chunk settings to {}: {e:#}",
                path.display()
            );
            updated
        }
    }
}

/// Insert top-level key lines before the first `[table]` header, or at the end
/// when there is none, so they stay top-level. Lines that begin with `#` are
/// comments and are never headers.
fn insert_top_level(text: &str, add: &str) -> String {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('[') {
            return format!("{}{add}\n{}", &text[..offset], &text[offset..]);
        }
        offset += line.len();
    }
    let mut out = text.to_owned();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(add);
    out
}

/// Replace `path` with `contents` through a temp file in the same directory, so
/// a crash mid-write cannot leave a half-written config behind.
fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut file =
            std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(contents.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// Write the template with `create_new`, so an existing file (including one that
/// appeared between the read and here) is never clobbered.
fn create_template(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file
            .write_all(TEMPLATE.as_bytes())
            .with_context(|| format!("writing {}", path.display())),
        // Someone else created it since we looked. Their file wins.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("creating {}", path.display())),
    }
}

/// Whether the document has a top-level key `key`, whatever its value.
fn defines_key(text: &str, key: &str) -> bool {
    text.parse::<toml::Table>()
        .is_ok_and(|table| table.contains_key(key))
}

fn parse(text: &str, path: &Path) -> Result<Config> {
    // An empty file, or one with only comments, is valid and means all defaults.
    let cfg: Config =
        toml::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
    if let Some(secs) = cfg.max_chunk_secs {
        anyhow::ensure!(
            secs.is_finite() && (MIN_MAX_CHUNK_SECS..=MAX_MAX_CHUNK_SECS).contains(&secs),
            "{}: max_chunk_secs must be between {MIN_MAX_CHUNK_SECS} and {MAX_MAX_CHUNK_SECS}, got {secs}",
            path.display()
        );
    }
    if let Some(bytes) = cfg.max_chunk_bytes {
        anyhow::ensure!(
            bytes >= MIN_MAX_CHUNK_BYTES,
            "{}: max_chunk_bytes must be at least {MIN_MAX_CHUNK_BYTES}, got {bytes}",
            path.display()
        );
    }
    if let Some(rms) = cfg.silence_rms {
        anyhow::ensure!(
            rms > 0.0 && rms.is_finite(),
            "{}: silence_rms must be a positive number, got {rms}",
            path.display()
        );
    }
    let r2 = &cfg.upload.r2;
    if r2.enabled {
        // Only checked when enabled, so a half-filled section costs nothing
        // until the user turns it on.
        let account = r2.account_id.as_deref().unwrap_or("").trim();
        anyhow::ensure!(
            !account.is_empty(),
            "{}: upload.r2.account_id is required when upload.r2 is enabled",
            path.display()
        );
        anyhow::ensure!(
            account.len() == 32 && account.bytes().all(|b| b.is_ascii_hexdigit()),
            "{}: upload.r2.account_id must be the 32-character hex id from the Cloudflare dashboard",
            path.display()
        );
        let bucket = r2.bucket.as_deref().unwrap_or("").trim();
        anyhow::ensure!(
            !bucket.is_empty(),
            "{}: upload.r2.bucket is required when upload.r2 is enabled",
            path.display()
        );
        crate::r2::check_bucket_name(bucket)
            .with_context(|| format!("{}: upload.r2.bucket", path.display()))?;
        anyhow::ensure!(
            r2.interval_secs >= 30,
            "{}: upload.r2.interval_secs must be at least 30, got {}",
            path.display(),
            r2.interval_secs
        );
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meetrs-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn missing_file_is_created_with_template_and_yields_defaults() {
        let path = scratch("create");
        let cfg = load_or_create(&path).expect("load");
        assert!(cfg.silence_rms.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);
    }

    #[test]
    fn existing_file_keeps_its_own_text_and_gains_only_the_chunk_keys() {
        let path = scratch("keep");
        std::fs::write(&path, "silence_rms = 0.05\n").unwrap();
        let cfg = load_or_create(&path).expect("load");
        assert_eq!(cfg.silence_rms, Some(0.05));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("silence_rms = 0.05\n"), "{text}");
        assert!(text.contains(MAX_CHUNK_SECS_BLOCK));
        assert!(text.contains(MAX_CHUNK_BYTES_BLOCK));
    }

    #[test]
    fn missing_chunk_keys_are_added_with_their_defaults() {
        let path = scratch("add");
        std::fs::write(&path, "silence_rms = 0.03").unwrap(); // no trailing newline
        let cfg = load_or_create(&path).expect("load");
        assert_eq!(cfg.max_chunk_secs, Some(150.0));
        assert_eq!(cfg.max_chunk_bytes, Some(99_000_000));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("max_chunk_secs = 150"), "{text}");
        assert!(text.contains("max_chunk_bytes = 99000000"), "{text}");
        // Second load: nothing left to add, so the file does not change.
        let before = text.clone();
        load_or_create(&path).expect("reload");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn chunk_keys_go_above_a_table_so_they_stay_top_level() {
        let path = scratch("table");
        let text = "silence_rms = 0.04\n\n[upload.r2]\nenabled = false\n";
        std::fs::write(&path, text).unwrap();
        let cfg = load_or_create(&path).expect("load");
        assert_eq!(cfg.max_chunk_secs, Some(150.0));
        assert_eq!(cfg.max_chunk_bytes, Some(99_000_000));
        let written = std::fs::read_to_string(&path).unwrap();
        let header = written.find("[upload.r2]").unwrap();
        assert!(
            written.find("max_chunk_secs = 150").unwrap() < header,
            "{written}"
        );
        assert!(
            written.find("max_chunk_bytes = 99000000").unwrap() < header,
            "{written}"
        );
        assert!(written.contains("enabled = false"));
    }

    #[test]
    fn a_defined_chunk_key_is_left_alone() {
        let path = scratch("defined");
        let text = "max_chunk_secs = 60\nmax_chunk_bytes = 50000000\n";
        std::fs::write(&path, text).unwrap();
        let cfg = load_or_create(&path).expect("load");
        assert_eq!(cfg.max_chunk_secs, Some(60.0));
        assert_eq!(cfg.max_chunk_bytes, Some(50_000_000));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn template_carries_both_chunk_blocks_verbatim() {
        assert!(TEMPLATE.contains(MAX_CHUNK_SECS_BLOCK));
        assert!(TEMPLATE.contains(MAX_CHUNK_BYTES_BLOCK));
    }

    #[test]
    fn chunk_limits_below_the_minimum_are_rejected() {
        assert!(parse("max_chunk_secs = 5\n", Path::new("x")).is_err());
        assert!(parse("max_chunk_secs = inf\n", Path::new("x")).is_err());
        assert!(parse("max_chunk_bytes = 1000\n", Path::new("x")).is_err());
        assert!(
            parse(
                "max_chunk_secs = 10\nmax_chunk_bytes = 10000000\n",
                Path::new("x")
            )
            .is_ok()
        );
    }

    #[test]
    fn template_itself_parses_to_defaults() {
        let cfg = parse(TEMPLATE, Path::new("template")).expect("template must parse");
        assert!(cfg.silence_rms.is_none());
        assert_eq!(cfg.max_chunk_secs, Some(150.0));
    }

    #[test]
    fn empty_file_means_defaults() {
        let cfg = parse("", Path::new("empty")).expect("empty must parse");
        assert!(cfg.silence_rms.is_none());
    }

    #[test]
    fn silence_rms_is_read() {
        let cfg = parse("silence_rms = 0.035\n", Path::new("x")).unwrap();
        assert_eq!(cfg.silence_rms, Some(0.035));
    }

    #[test]
    fn unknown_key_is_an_error_so_typos_surface() {
        let err = parse("silence_rmss = 0.03\n", Path::new("x")).unwrap_err();
        assert!(format!("{err:#}").contains("silence_rmss"), "{err:#}");
    }

    #[test]
    fn non_positive_or_non_finite_threshold_is_rejected() {
        for bad in ["0", "-0.1", "nan", "inf"] {
            let text = format!("silence_rms = {bad}\n");
            assert!(
                parse(&text, Path::new("x")).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn upload_is_off_and_unchecked_by_default() {
        let cfg = parse("[upload.r2]\nbucket = \"NOT VALID\"\n", Path::new("x")).unwrap();
        assert!(!cfg.upload.r2.enabled);
    }

    #[test]
    fn enabled_upload_needs_account_and_bucket() {
        let no_account = "[upload.r2]\nenabled = true\nbucket = \"hatcher-meetrs\"\n";
        assert!(parse(no_account, Path::new("x")).is_err());
        let no_bucket =
            "[upload.r2]\nenabled = true\naccount_id = \"0123456789abcdef0123456789abcdef\"\n";
        assert!(parse(no_bucket, Path::new("x")).is_err());
    }

    #[test]
    fn enabled_upload_with_full_settings_parses() {
        let text = "[upload.r2]\nenabled = true\naccount_id = \"0123456789abcdef0123456789abcdef\"\nbucket = \"hatcher-meetrs\"\nprefix = \"meetings/\"\n";
        let cfg = parse(text, Path::new("x")).unwrap();
        assert!(cfg.upload.r2.enabled);
        assert_eq!(cfg.upload.r2.bucket.as_deref(), Some("hatcher-meetrs"));
        assert_eq!(cfg.upload.r2.prefix, "meetings/");
    }

    #[test]
    fn enabled_upload_rejects_a_bad_bucket_name() {
        let text = "[upload.r2]\nenabled = true\naccount_id = \"0123456789abcdef0123456789abcdef\"\nbucket = \"Bad_Name\"\n";
        assert!(parse(text, Path::new("x")).is_err());
    }

    #[test]
    fn upload_interval_defaults_to_five_minutes_and_has_a_floor() {
        let on = "[upload.r2]\nenabled = true\naccount_id = \"0123456789abcdef0123456789abcdef\"\nbucket = \"hatcher-meetrs\"\n";
        assert_eq!(
            parse(on, Path::new("x")).unwrap().upload.r2.interval_secs,
            300
        );
        let too_fast = format!("{on}interval_secs = 5\n");
        assert!(parse(&too_fast, Path::new("x")).is_err());
    }

    #[test]
    fn malformed_file_is_an_error_and_is_left_untouched() {
        let path = scratch("malformed");
        let text = "max_chunk_secs =\n";
        std::fs::write(&path, text).unwrap();
        assert!(load_or_create(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn an_inline_table_at_the_top_level_is_rejected() {
        // TOML has no top-level flow mapping, so this is malformed, not a file to edit.
        assert!(parse("{silence_rms = 0.03}\n", Path::new("x")).is_err());
    }

    #[test]
    fn chunk_secs_above_a_day_is_rejected() {
        assert!(parse("max_chunk_secs = 1e300\n", Path::new("x")).is_err());
        assert!(parse("max_chunk_secs = 86400\n", Path::new("x")).is_ok());
    }

    #[test]
    fn account_id_must_be_32_hex_digits() {
        let bad =
            "[upload.r2]\nenabled = true\naccount_id = \"abc/def\"\nbucket = \"hatcher-meetrs\"\n";
        assert!(parse(bad, Path::new("x")).is_err());
    }

    #[test]
    fn audio_defaults_to_the_default_mic_and_system_audio_on() {
        let cfg = parse("", Path::new("x")).unwrap();
        assert_eq!(cfg.audio.input_device(), None);
        assert!(cfg.audio.system_audio);
    }

    #[test]
    fn audio_section_is_read_and_a_blank_device_means_default() {
        let cfg = parse(
            "[audio]\ninput_device = \"alsa_input.usb-mic\"\nsystem_audio = false\n",
            Path::new("x"),
        )
        .unwrap();
        assert_eq!(cfg.audio.input_device(), Some("alsa_input.usb-mic"));
        assert!(!cfg.audio.system_audio);
        let blank = parse("[audio]\ninput_device = \"  \"\n", Path::new("x")).unwrap();
        assert_eq!(blank.audio.input_device(), None);
    }

    #[test]
    fn template_documents_the_audio_section() {
        assert!(TEMPLATE.contains("# [audio]"));
        assert!(TEMPLATE.contains("# system_audio = true"));
    }

    #[test]
    fn save_keeps_comments_and_unmanaged_text() {
        let path = scratch("save-keep");
        let text = "# my own note\nmax_chunk_secs = 150 # trailing\n\n# r2 below\n[upload.r2]\nenabled = false\n";
        std::fs::write(&path, text).unwrap();
        let mut cfg = parse(text, &path).unwrap();
        cfg.max_chunk_secs = Some(90.0);
        cfg.audio.system_audio = false;
        cfg.audio.input_device = Some("alsa_input.usb-mic".into());
        let saved = save_at(&path, &cfg).unwrap();
        assert_eq!(saved.max_chunk_secs, Some(90.0));
        assert!(!saved.audio.system_audio);

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.starts_with("# my own note\nmax_chunk_secs = 90"),
            "{written}"
        );
        assert!(written.contains("# trailing"), "{written}");
        assert!(written.contains("# r2 below\n[upload.r2]"), "{written}");
        assert!(written.contains("[audio]"), "{written}");
        assert!(
            written.contains("input_device = \"alsa_input.usb-mic\""),
            "{written}"
        );
        assert!(written.contains("system_audio = false"), "{written}");
        // And it loads back to the same settings.
        let reloaded = load_or_create(&path).unwrap();
        assert_eq!(reloaded.audio, cfg.audio);
    }

    #[test]
    fn save_of_unchanged_defaults_adds_no_tables() {
        let path = scratch("save-defaults");
        std::fs::write(&path, TEMPLATE).unwrap();
        let cfg = parse(TEMPLATE, &path).unwrap();
        save_at(&path, &cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);
    }

    #[test]
    fn save_with_no_file_starts_from_the_template() {
        let path = scratch("save-missing");
        std::fs::remove_file(&path).ok();
        let cfg = Config {
            silence_rms: Some(0.03),
            ..Config::default()
        };
        save_at(&path, &cfg).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("# meetrs configuration."), "{written}");
        assert!(written.contains("silence_rms = 0.03"), "{written}");
    }

    #[test]
    fn save_removes_an_unset_optional_key() {
        let path = scratch("save-remove");
        std::fs::write(&path, "silence_rms = 0.05\n[audio]\ninput_device = \"x\"\n").unwrap();
        let cfg = Config::default();
        let saved = save_at(&path, &cfg).unwrap();
        assert_eq!(saved.silence_rms, None);
        assert_eq!(saved.audio.input_device(), None);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("silence_rms"), "{written}");
        assert!(!written.contains("input_device"), "{written}");
    }

    #[test]
    fn removing_a_key_keeps_the_comment_above_it() {
        let path = scratch("save-remove-comment");
        let text = "# chunk note\nmax_chunk_secs = 150\nmax_chunk_bytes = 99000000\n\n# threshold note\nsilence_rms = 0.05\n\n# audio note\n[audio]\n# mic note\ninput_device = \"x\"\nsystem_audio = true\n";
        std::fs::write(&path, text).unwrap();
        save_at(&path, &Config::default()).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        for note in [
            "# chunk note",
            "# threshold note",
            "# audio note",
            "# mic note",
        ] {
            assert!(written.contains(note), "{note} lost:\n{written}");
        }
        assert!(!written.contains("silence_rms ="), "{written}");
        assert!(!written.contains("input_device ="), "{written}");
    }

    #[test]
    fn save_refuses_an_invalid_value_and_leaves_the_file_alone() {
        let path = scratch("save-invalid");
        let text = "max_chunk_secs = 150\n";
        std::fs::write(&path, text).unwrap();
        let cfg = Config {
            max_chunk_secs: Some(1.0),
            ..Config::default()
        };
        assert!(save_at(&path, &cfg).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn save_writes_r2_settings_under_one_header() {
        let path = scratch("save-r2");
        std::fs::write(&path, "").unwrap();
        let mut cfg = Config::default();
        cfg.upload.r2 = R2Upload {
            enabled: true,
            account_id: Some("0123456789abcdef0123456789abcdef".into()),
            bucket: Some("hatcher-meetrs".into()),
            prefix: "meetings/".into(),
            interval_secs: 120,
        };
        let saved = save_at(&path, &cfg).unwrap();
        assert_eq!(saved.upload, cfg.upload);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("[upload.r2]"), "{written}");
        assert!(!written.contains("[upload]\n"), "{written}");
    }

    #[test]
    fn save_refuses_a_file_that_is_not_toml() {
        let path = scratch("save-broken");
        let text = "max_chunk_secs =\n";
        std::fs::write(&path, text).unwrap();
        assert!(save_at(&path, &Config::default()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn malformed_toml_is_an_error() {
        assert!(parse("silence_rms = [0.1\n", Path::new("x")).is_err());
    }
}

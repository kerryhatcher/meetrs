//! Platform system-audio + microphone capture.
//!
//! Each platform provides the same contract (see the CONTRACT block in its
//! backend module); the rest of the crate imports only from here and never
//! names a backend directly.
//!
//! - macOS: `macos.rs`, Core Audio process tap + aggregate device.
//! - everything else: `linux.rs`, PipeWire (mic + default sink monitor).

/// What a capture records. Built from the `[audio]` config section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The microphone, by the backend's stable id (see [`InputDevice::id`]).
    /// `None` means the system default input.
    pub input_device: Option<String>,
    /// Capture system audio. When false the system channels still exist in the
    /// stream, so the layout and everything downstream stay the same, but they
    /// carry only zeros.
    pub system_audio: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            input_device: None,
            system_audio: true,
        }
    }
}

impl Options {
    pub fn from_config(audio: &crate::config::Audio) -> Self {
        Self {
            input_device: audio.input_device().map(str::to_owned),
            system_audio: audio.system_audio,
        }
    }

    /// The chosen input device, with a blank id read as "default".
    pub fn input_device(&self) -> Option<&str> {
        self.input_device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// One microphone (or other capture source) the user can pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevice {
    /// Stable id, saved in config.toml: the PipeWire node name on Linux, the
    /// Core Audio device UID on macOS.
    pub id: String,
    /// What to show the user.
    pub name: String,
}

/// The inputs available now, and which of them is the system default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "gui"),
    expect(dead_code, reason = "only meetrs-gui lists devices")
)]
pub struct DeviceList {
    pub devices: Vec<InputDevice>,
    /// The id of the default input, when the backend could tell.
    pub default: Option<String>,
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "Core Audio process tap and IOProc FFI; each block has a SAFETY comment"
)]
mod macos;
#[cfg(target_os = "macos")]
#[expect(
    unused_imports,
    reason = "named only via io_stats()'s return type; kept as public API"
)]
pub use macos::IoStats;
#[cfg(target_os = "macos")]
#[cfg_attr(
    not(feature = "gui"),
    expect(unused_imports, reason = "only meetrs-gui lists devices")
)]
pub use macos::list_input_devices;
#[cfg(target_os = "macos")]
pub use macos::{dropped_samples, io_stats, start, stop};

/// macOS has no post-startup stream fault reporting yet. Its device loss shows
/// up as silence in the leg's level meter instead.
#[cfg(target_os = "macos")]
pub fn take_stream_fault() -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
mod linux;
#[cfg(not(target_os = "macos"))]
#[expect(
    unused_imports,
    reason = "named only via io_stats()'s return type; kept as public API"
)]
pub use linux::IoStats;
#[cfg(not(target_os = "macos"))]
#[cfg_attr(
    not(feature = "gui"),
    expect(unused_imports, reason = "only meetrs-gui lists devices")
)]
pub use linux::list_input_devices;
#[cfg(not(target_os = "macos"))]
pub use linux::{dropped_samples, io_stats, start, stop, take_stream_fault};

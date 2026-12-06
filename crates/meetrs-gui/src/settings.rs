//! The settings screen: a form over `~/.meetrs/config.toml`.
//!
//! The form holds text, as typed, and is converted to a [`Config`] only on
//! save. `config::save` then applies the same validation a load does, so the
//! GUI can never write a file the terminal recorder would refuse.

use iced::widget::{
    button, column, container, pick_list, row, rule, scrollable, space, text, text_input, toggler,
};
use iced::{Alignment, Element, Length};
use meetrs_core::capture::DeviceList;
use meetrs_core::config::{Audio, Config, R2Upload, Upload};
use std::fmt;

/// Every editable setting, as the form shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// `None` is the system default input.
    pub input_device: Option<String>,
    pub system_audio: bool,
    pub max_chunk_secs: String,
    pub max_chunk_bytes: String,
    /// Blank means the built-in default.
    pub silence_rms: String,
    pub r2_enabled: bool,
    pub r2_account_id: String,
    pub r2_bucket: String,
    pub r2_prefix: String,
    pub r2_interval_secs: String,
}

/// One edit to the form.
#[derive(Debug, Clone)]
pub enum Edit {
    InputDevice(DeviceChoice),
    SystemAudio(bool),
    MaxChunkSecs(String),
    MaxChunkBytes(String),
    SilenceRms(String),
    R2Enabled(bool),
    R2AccountId(String),
    R2Bucket(String),
    R2Prefix(String),
    R2Interval(String),
}

impl Form {
    pub fn from_config(cfg: &Config) -> Self {
        let r2 = &cfg.upload.r2;
        Self {
            input_device: cfg.audio.input_device().map(str::to_owned),
            system_audio: cfg.audio.system_audio,
            max_chunk_secs: format_secs(
                cfg.max_chunk_secs
                    .unwrap_or(meetrs_core::types::DEFAULT_MAX_CHUNK.as_secs_f64()),
            ),
            max_chunk_bytes: cfg
                .max_chunk_bytes
                .unwrap_or(meetrs_core::types::DEFAULT_MAX_CHUNK_BYTES)
                .to_string(),
            silence_rms: cfg.silence_rms.map_or_default(|v| v.to_string()),
            r2_enabled: r2.enabled,
            r2_account_id: r2.account_id.clone().unwrap_or_default(),
            r2_bucket: r2.bucket.clone().unwrap_or_default(),
            r2_prefix: r2.prefix.clone(),
            r2_interval_secs: r2.interval_secs.to_string(),
        }
    }

    pub fn apply(&mut self, edit: Edit) {
        match edit {
            Edit::InputDevice(choice) => self.input_device = choice.id,
            Edit::SystemAudio(on) => self.system_audio = on,
            Edit::MaxChunkSecs(v) => self.max_chunk_secs = v,
            Edit::MaxChunkBytes(v) => self.max_chunk_bytes = v,
            Edit::SilenceRms(v) => self.silence_rms = v,
            Edit::R2Enabled(on) => self.r2_enabled = on,
            Edit::R2AccountId(v) => self.r2_account_id = v,
            Edit::R2Bucket(v) => self.r2_bucket = v,
            Edit::R2Prefix(v) => self.r2_prefix = v,
            Edit::R2Interval(v) => self.r2_interval_secs = v,
        }
    }

    /// The config this form describes. Only checks that numbers are numbers;
    /// ranges are left to `config::save`, so there is one set of rules.
    ///
    /// # Errors
    ///
    /// Names the first field that is not a number.
    pub fn to_config(&self) -> Result<Config, String> {
        let max_chunk_secs = parse_num::<f64>(&self.max_chunk_secs, "Longest chunk (seconds)")?;
        let max_chunk_bytes = parse_num::<u64>(&self.max_chunk_bytes, "Largest chunk (bytes)")?;
        let silence_rms = match self.silence_rms.trim() {
            "" => None,
            v => Some(parse_num::<f32>(v, "Silence threshold")?),
        };
        let interval_secs = parse_num::<u64>(&self.r2_interval_secs, "Upload interval (seconds)")?;
        let non_empty = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
        Ok(Config {
            silence_rms,
            max_chunk_secs: Some(max_chunk_secs),
            max_chunk_bytes: Some(max_chunk_bytes),
            audio: Audio {
                input_device: self.input_device.clone(),
                system_audio: self.system_audio,
            },
            upload: Upload {
                r2: R2Upload {
                    enabled: self.r2_enabled,
                    account_id: non_empty(&self.r2_account_id),
                    bucket: non_empty(&self.r2_bucket),
                    prefix: self.r2_prefix.trim().to_owned(),
                    interval_secs,
                },
            },
        })
    }
}

fn parse_num<T: std::str::FromStr>(value: &str, field: &str) -> Result<T, String> {
    value
        .trim()
        .replace('_', "")
        .parse()
        .map_err(|_| format!("{field}: {:?} is not a number", value.trim()))
}

/// `150` rather than `150.0` for whole seconds.
fn format_secs(secs: f64) -> String {
    let s = secs.to_string();
    s.strip_suffix(".0").map_or(s.clone(), str::to_owned)
}

/// One entry in the microphone list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceChoice {
    /// `None` is "the system default".
    pub id: Option<String>,
    pub label: String,
}

impl fmt::Display for DeviceChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// The microphone list: "System default" first, then every device found. A
/// configured device that is not connected stays in the list, marked, so the
/// choice is visible and can be kept.
pub fn device_choices(list: Option<&DeviceList>, selected: Option<&str>) -> Vec<DeviceChoice> {
    let default_name = list.and_then(|l| {
        let id = l.default.as_deref()?;
        Some(
            l.devices
                .iter()
                .find(|d| d.id == id)
                .map_or(id, |d| d.name.as_str()),
        )
    });
    let mut out = vec![DeviceChoice {
        id: None,
        label: match default_name {
            Some(name) => format!("System default ({name})"),
            None => "System default".to_owned(),
        },
    }];
    if let Some(list) = list {
        out.extend(list.devices.iter().map(|d| DeviceChoice {
            id: Some(d.id.clone()),
            label: d.name.clone(),
        }));
    }
    if let Some(id) = selected
        && !out.iter().any(|c| c.id.as_deref() == Some(id))
    {
        out.push(DeviceChoice {
            id: Some(id.to_owned()),
            label: if list.is_some() {
                format!("{id} (not connected)")
            } else {
                id.to_owned()
            },
        });
    }
    out
}

/// What the settings screen needs from the app to draw itself.
pub struct View<'a, M> {
    pub form: &'a Form,
    pub devices: Option<&'a DeviceList>,
    pub devices_error: Option<&'a str>,
    pub listing: bool,
    pub dirty: bool,
    pub saving_note: Option<&'a Result<String, String>>,
    pub recording: bool,
    pub on_edit: fn(Edit) -> M,
    pub on_refresh: M,
    pub on_save: M,
    pub on_revert: M,
}

const LABEL_WIDTH: f32 = 220.0;

fn field<'a, M: 'a>(
    label: &'a str,
    help: &'a str,
    input: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    column![
        row![text(label).width(LABEL_WIDTH), input.into()]
            .spacing(12)
            .align_y(Alignment::Center),
        row![
            space().width(LABEL_WIDTH),
            text(help).size(13).style(text::secondary)
        ]
        .spacing(12),
    ]
    .spacing(4)
    .into()
}

fn section<'a, M: 'a>(title: &'a str, body: Element<'a, M>) -> Element<'a, M> {
    column![text(title).size(18), rule::horizontal(1), body]
        .spacing(10)
        .into()
}

pub fn view<'a, M: Clone + 'static>(v: &View<'a, M>) -> Element<'a, M> {
    let mut save = button(text("Save")).style(button::primary);
    let mut revert = button(text("Revert")).style(button::secondary);
    if v.dirty {
        save = save.on_press(v.on_save.clone());
        revert = revert.on_press(v.on_revert.clone());
    }
    let status: Element<'a, M> = match v.saving_note {
        Some(Ok(msg)) => text(msg.clone()).style(text::success).into(),
        Some(Err(msg)) => text(msg.clone()).style(text::danger).into(),
        None if v.dirty && v.recording => text("Changes apply to the next recording.")
            .style(text::secondary)
            .into(),
        None if v.dirty => text("Unsaved changes.").style(text::secondary).into(),
        None => space().into(),
    };
    let footer = row![save, revert, status]
        .spacing(10)
        .align_y(Alignment::Center);

    let body = column![
        section("Audio", audio_section(v)),
        section("Chunks", chunk_section(v.form, v.on_edit)),
        section("Upload", upload_section(v.form, v.on_edit)),
    ]
    .spacing(28)
    .padding(4);

    column![
        scrollable(container(body).padding([0, 16])).height(Length::Fill),
        rule::horizontal(1),
        footer,
    ]
    .spacing(12)
    .into()
}

fn audio_section<'a, M: Clone + 'static>(v: &View<'a, M>) -> Element<'a, M> {
    let form = v.form;
    let on_edit = v.on_edit;
    let choices = device_choices(v.devices, form.input_device.as_deref());
    let selected = choices.iter().find(|c| c.id == form.input_device).cloned();
    let mut refresh = button(text(if v.listing { "Looking…" } else { "Refresh" }));
    if !v.listing {
        refresh = refresh.on_press(v.on_refresh.clone());
    }
    let mic_row = row![
        pick_list(choices, selected, move |c| on_edit(Edit::InputDevice(c)))
            .width(Length::Fill)
            .placeholder("System default"),
        refresh,
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    let mic_help = v.devices_error.unwrap_or(
        "The microphone to record. System default follows the input chosen in your system settings when recording starts.",
    );

    column![
        field("Microphone", mic_help, mic_row),
        field(
            "Record system audio",
            "Off records the microphone only. The system channels are kept, as silence, so files stay the same shape.",
            toggler(form.system_audio).on_toggle(move |on| on_edit(Edit::SystemAudio(on))),
        ),
    ]
    .spacing(14)
    .into()
}

fn chunk_section<M: Clone + 'static>(form: &Form, on_edit: fn(Edit) -> M) -> Element<'_, M> {
    column![
        field(
            "Longest chunk (seconds)",
            "Continuous speech before a chunk is closed. A chunk also closes after 2 s of silence. Minimum 10.",
            text_input("150", &form.max_chunk_secs)
                .on_input(move |s| on_edit(Edit::MaxChunkSecs(s))),
        ),
        field(
            "Largest chunk (bytes)",
            "A chunk is closed before its WAV passes this. Uploads refuse larger files. Minimum 10000000.",
            text_input("99000000", &form.max_chunk_bytes)
                .on_input(move |s| on_edit(Edit::MaxChunkBytes(s))),
        ),
        field(
            "Silence threshold (RMS)",
            "Used only if the voice detector fails to load. Leave blank for the default, 0.02.",
            text_input("0.02", &form.silence_rms).on_input(move |s| on_edit(Edit::SilenceRms(s))),
        ),
    ]
    .spacing(14)
    .into()
}

fn upload_section<M: Clone + 'static>(form: &Form, on_edit: fn(Edit) -> M) -> Element<'_, M> {
    column![
        field(
            "Upload to R2",
            "Credentials come from MEETRS_R2_ACCESS_KEY_ID and MEETRS_R2_SECRET_ACCESS_KEY, never from this file.",
            toggler(form.r2_enabled).on_toggle(move |on| on_edit(Edit::R2Enabled(on))),
        ),
        field(
            "Account id",
            "The 32-character hex id from the Cloudflare dashboard.",
            text_input("", &form.r2_account_id).on_input(move |s| on_edit(Edit::R2AccountId(s))),
        ),
        field(
            "Bucket",
            "",
            text_input("", &form.r2_bucket).on_input(move |s| on_edit(Edit::R2Bucket(s))),
        ),
        field(
            "Key prefix",
            "For example meetings/. Blank is the bucket root.",
            text_input("", &form.r2_prefix).on_input(move |s| on_edit(Edit::R2Prefix(s))),
        ),
        field(
            "Upload interval (seconds)",
            "How often changes are sent while recording. Minimum 30.",
            text_input("300", &form.r2_interval_secs)
                .on_input(move |s| on_edit(Edit::R2Interval(s))),
        ),
    ]
    .spacing(14)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use meetrs_core::capture::InputDevice;

    fn devices() -> DeviceList {
        DeviceList {
            devices: vec![
                InputDevice {
                    id: "usb".into(),
                    name: "USB Mic".into(),
                },
                InputDevice {
                    id: "builtin".into(),
                    name: "Built-in".into(),
                },
            ],
            default: Some("builtin".into()),
        }
    }

    #[test]
    fn the_default_comes_first_and_names_the_current_default_device() {
        let list = devices();
        let choices = device_choices(Some(&list), None);
        assert_eq!(choices[0].id, None);
        assert_eq!(choices[0].label, "System default (Built-in)");
        assert_eq!(choices.len(), 3);
    }

    #[test]
    fn a_configured_device_that_is_gone_stays_selectable() {
        let list = devices();
        let choices = device_choices(Some(&list), Some("unplugged"));
        let missing = choices.last().unwrap();
        assert_eq!(missing.id.as_deref(), Some("unplugged"));
        assert!(missing.label.contains("not connected"), "{}", missing.label);
        // Present devices are not duplicated.
        assert_eq!(device_choices(Some(&list), Some("usb")).len(), 3);
    }

    #[test]
    fn before_listing_the_configured_device_shows_by_id() {
        let choices = device_choices(None, Some("usb"));
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[1].label, "usb");
    }

    #[test]
    fn a_form_round_trips_the_config() {
        let cfg = Config {
            max_chunk_secs: Some(90.0),
            max_chunk_bytes: Some(50_000_000),
            silence_rms: Some(0.03),
            audio: Audio {
                input_device: Some("usb".into()),
                system_audio: false,
            },
            upload: Upload {
                r2: R2Upload {
                    enabled: true,
                    account_id: Some("0123456789abcdef0123456789abcdef".into()),
                    bucket: Some("b".into()),
                    prefix: "m/".into(),
                    interval_secs: 60,
                },
            },
        };
        let form = Form::from_config(&cfg);
        assert_eq!(form.max_chunk_secs, "90");
        assert_eq!(form.to_config().unwrap().audio, cfg.audio);
        let back = form.to_config().unwrap();
        assert_eq!(back.max_chunk_secs, cfg.max_chunk_secs);
        assert_eq!(back.max_chunk_bytes, cfg.max_chunk_bytes);
        assert_eq!(back.silence_rms, cfg.silence_rms);
        assert_eq!(back.upload, cfg.upload);
    }

    #[test]
    fn defaults_fill_the_chunk_fields_and_leave_the_threshold_blank() {
        let form = Form::from_config(&Config::default());
        assert_eq!(form.max_chunk_secs, "150");
        assert_eq!(form.max_chunk_bytes, "99000000");
        assert_eq!(form.silence_rms, "");
        assert_eq!(form.to_config().unwrap().silence_rms, None);
    }

    #[test]
    fn a_field_that_is_not_a_number_is_named() {
        let mut form = Form::from_config(&Config::default());
        form.apply(Edit::MaxChunkBytes("lots".into()));
        let err = form.to_config().unwrap_err();
        assert!(err.contains("Largest chunk"), "{err}");
        form.apply(Edit::MaxChunkBytes("99_000_000".into()));
        assert_eq!(form.to_config().unwrap().max_chunk_bytes, Some(99_000_000));
    }

    #[test]
    fn choosing_the_default_clears_the_device() {
        let mut form = Form::from_config(&Config::default());
        form.apply(Edit::InputDevice(DeviceChoice {
            id: Some("usb".into()),
            label: "USB".into(),
        }));
        assert_eq!(form.input_device.as_deref(), Some("usb"));
        form.apply(Edit::InputDevice(DeviceChoice {
            id: None,
            label: "System default".into(),
        }));
        assert_eq!(form.to_config().unwrap().audio.input_device, None);
    }
}

//! `meetrs-gui`: the iced desktop front end.
//!
//! It records through the same `session` code as the terminal recorder and
//! reads and writes the same `~/.meetrs/config.toml`. Two screens:
//!
//! - Recorder: start and stop, level meters, the live transcript, and a log
//!   of chunks and notes.
//! - Settings: microphone choice, system audio on or off, chunk limits, and
//!   R2 upload, saved with `config::save`.
//!
//! Nothing slow runs on the UI thread. Starting (model check, capture start,
//! preflight), stopping (transcription, compression, upload) and listing
//! devices each run on a short-lived thread that reports through an `Event`
//! channel. A 50 ms timer drains that channel and the session's status channel
//! while anything is in flight, the same cadence the terminal UI polls at.
//!
//! The single-instance lock is held only while a recording runs, so the GUI
//! can stay open beside `meetrs --search` and friends. Closing the window
//! during a recording stops it cleanly first: the last chunk is closed and
//! transcribed before the app exits.

mod settings;

use iced::widget::{button, column, container, progress_bar, row, rule, scrollable, space, text};
use iced::{Alignment, Element, Length, Subscription, Task, window};
use meetrs_core::capture::{self, DeviceList};
use meetrs_core::config;
use meetrs_core::lock::{self, InstanceLock};
use meetrs_core::session::{self, Note, Recording};
use meetrs_core::types::{FLOOR_DB, Status, to_dbfs};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

type ButtonStyle = fn(&iced::Theme, button::Status) -> button::Style;

/// Poll cadence while something is in flight.
const TICK: Duration = Duration::from_millis(50);
/// How long a peak stays on the meter before it decays.
const PEAK_HOLD: Duration = Duration::from_millis(1500);
/// Bounds on the on-screen history. The files on disk are the full record.
const TRANSCRIPT_HISTORY: usize = 500;
const LOG_HISTORY: usize = 200;
/// Embedded 64x64 RGBA window icon generated from `assets/meetrs-logo.svg`.
const ICON_RGBA: &[u8] = include_bytes!("../assets/icon-64.rgba");

fn main() -> anyhow::Result<()> {
    run()
}

/// Runs the GUI until its window closes.
///
/// # Errors
///
/// Returns an error when the window or renderer cannot be created.
fn run() -> anyhow::Result<()> {
    // whisper.cpp logs to stderr by default; route it into the `log` crate,
    // which has no backend here, as the terminal recorder does.
    meetrs_core::transcribe::install_logging_hooks();

    iced::application(App::boot, App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .window(window::Settings {
            size: iced::Size::new(960.0, 720.0),
            min_size: Some(iced::Size::new(640.0, 480.0)),
            icon: window::icon::from_rgba(ICON_RGBA.to_vec(), 64, 64).ok(),
            // A close during a recording must stop it first; see CloseRequested.
            exit_on_close_request: false,
            ..window::Settings::default()
        })
        .run()
        .map_err(|e| anyhow::anyhow!("running the GUI: {e}"))
}

/// What a worker thread reports back.
enum Event {
    Note(Note),
    Started(Box<Started>),
    StartFailed(String),
    Finished(Result<Vec<PathBuf>, String>),
    Devices(Result<DeviceList, String>),
}

struct Started {
    recording: Recording,
    rx: Receiver<Status>,
    lock: InstanceLock,
}

enum Phase {
    Idle,
    Starting,
    Recording {
        recording: Box<Recording>,
        lock: InstanceLock,
        since: Instant,
    },
    Finishing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Recorder,
    Settings,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    Show(Page),
    Start,
    Stop,
    Edit(settings::Edit),
    RefreshDevices,
    Save,
    Revert,
    CloseRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Severity {
    Info,
    Warning,
    Error,
}

/// One meter's state.
#[derive(Default, Clone, Copy)]
struct Meter {
    rms: f32,
    peak: f32,
    peak_at: Option<Instant>,
}

impl Meter {
    fn update(&mut self, rms: f32, peak: f32, now: Instant) {
        self.rms = rms;
        let held = self
            .peak_at
            .is_some_and(|at| now.duration_since(at) < PEAK_HOLD);
        if peak >= self.peak || !held {
            self.peak = peak;
            self.peak_at = Some(now);
        }
    }
}

/// What the recorder screen shows about the current or last recording. Reset
/// when a new recording starts.
struct SessionView {
    mic: Meter,
    system: Meter,
    in_silence: bool,
    idle: bool,
    chunks: u32,
    recorded: Duration,
    backlog: usize,
    dropped: u64,
    session_dir: Option<PathBuf>,
    download: Option<(u64, u64)>,
    transcript: VecDeque<String>,
}

impl Default for SessionView {
    fn default() -> Self {
        Self {
            mic: Meter::default(),
            system: Meter::default(),
            in_silence: true,
            idle: false,
            chunks: 0,
            recorded: Duration::ZERO,
            backlog: 0,
            dropped: 0,
            session_dir: None,
            download: None,
            transcript: VecDeque::new(),
        }
    }
}

struct App {
    page: Page,
    phase: Phase,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    status_rx: Option<Receiver<Status>>,
    quit_when_idle: bool,

    // Recorder screen.
    session: SessionView,
    log: VecDeque<(Severity, String)>,

    // Settings screen.
    form: settings::Form,
    saved: settings::Form,
    save_note: Option<Result<String, String>>,
    config_error: Option<String>,
    devices: Option<DeviceList>,
    devices_error: Option<String>,
    listing: bool,
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        let (events_tx, events_rx) = mpsc::channel();
        // A malformed file is reported and recording is held back until it is
        // fixed, as the terminal recorder refuses to start on one.
        let config_error = config::init().err().map(|e| format!("{e:#}"));
        let form = settings::Form::from_config(config::get());
        let mut app = Self {
            page: Page::Recorder,
            phase: Phase::Idle,
            events_tx,
            events_rx,
            status_rx: None,
            quit_when_idle: false,
            session: SessionView::default(),
            log: VecDeque::new(),
            saved: form.clone(),
            form,
            save_note: None,
            config_error,
            devices: None,
            devices_error: None,
            listing: false,
        };
        if let Some(err) = app.config_error.clone() {
            app.push_log(Severity::Error, err);
            app.page = Page::Settings;
        }
        app.list_devices();
        (app, Task::none())
    }

    fn title(&self) -> String {
        match self.phase {
            Phase::Recording { .. } => "meetrs — recording".into(),
            _ => "meetrs".into(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let close = window::close_requests().map(|_| Message::CloseRequested);
        let busy = !matches!(self.phase, Phase::Idle) || self.listing;
        if busy {
            Subscription::batch([iced::time::every(TICK).map(|_| Message::Tick), close])
        } else {
            close
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => {
                self.drain_status();
                self.drain_events();
                if self.quit_when_idle && matches!(self.phase, Phase::Idle) {
                    return iced::exit();
                }
            }
            Message::Show(page) => self.page = page,
            Message::Start => self.start(),
            Message::Stop => self.stop(),
            Message::Edit(edit) => {
                self.form.apply(edit);
                self.save_note = None;
            }
            Message::RefreshDevices => self.list_devices(),
            Message::Save => self.save(),
            Message::Revert => {
                self.form = self.saved.clone();
                self.save_note = None;
            }
            Message::CloseRequested => match self.phase {
                Phase::Idle => return iced::exit(),
                // Stop first, and exit once the session has finished, so the
                // last chunk is closed and transcribed.
                Phase::Recording { .. } => {
                    self.quit_when_idle = true;
                    self.push_log(
                        Severity::Info,
                        "Stopping the recording before closing…".into(),
                    );
                    self.stop();
                }
                Phase::Starting | Phase::Finishing => {
                    self.quit_when_idle = true;
                    self.push_log(
                        Severity::Info,
                        "Closing once the current step finishes…".into(),
                    );
                }
            },
        }
        Task::none()
    }

    fn push_log(&mut self, severity: Severity, msg: String) {
        if self.log.len() == LOG_HISTORY {
            self.log.pop_front();
        }
        self.log.push_back((severity, msg));
    }

    fn list_devices(&mut self) {
        if self.listing {
            return;
        }
        self.listing = true;
        let tx = self.events_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("meetrs-gui-devices".into())
            .spawn(move || {
                let result = capture::list_input_devices().map_err(|e| format!("{e:#}"));
                let _ = tx.send(Event::Devices(result));
            });
        if let Err(e) = spawned {
            self.listing = false;
            self.devices_error = Some(format!("listing devices: {e}"));
        }
    }

    fn start(&mut self) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        if let Some(err) = &self.config_error {
            let msg = format!("Fix the config before recording: {err}");
            self.push_log(Severity::Error, msg);
            return;
        }
        self.session = SessionView::default();
        self.phase = Phase::Starting;
        let tx = self.events_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("meetrs-gui-start".into())
            .spawn(move || {
                let result = (|| -> anyhow::Result<Started> {
                    // Held for the recording only; see the module docs.
                    let lock = lock::acquire()?;
                    let mut note = |n: Note| {
                        let _ = tx.send(Event::Note(n));
                    };
                    let (recording, rx) = session::start(&mut note)?;
                    Ok(Started {
                        recording,
                        rx,
                        lock,
                    })
                })();
                let _ = tx.send(match result {
                    Ok(started) => Event::Started(Box::new(started)),
                    Err(e) => Event::StartFailed(format!("{e:#}")),
                });
            });
        if let Err(e) = spawned {
            self.phase = Phase::Idle;
            self.push_log(Severity::Error, format!("starting: {e}"));
        }
    }

    fn stop(&mut self) {
        let Phase::Recording {
            recording, lock, ..
        } = std::mem::replace(&mut self.phase, Phase::Finishing)
        else {
            return;
        };
        recording.stop.stop();
        self.push_log(
            Severity::Info,
            "Stopping: closing the last chunk and finishing transcription…".into(),
        );
        let tx = self.events_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("meetrs-gui-finish".into())
            .spawn(move || {
                let mut note = |n: Note| {
                    let _ = tx.send(Event::Note(n));
                };
                let result = recording
                    .stop(&mut note)
                    .and_then(|stopped| stopped.finish(&mut note))
                    .map_err(|e| format!("{e:#}"));
                // Released only once every file is written and compressed.
                drop(lock);
                let _ = tx.send(Event::Finished(result));
            });
        if let Err(e) = spawned {
            // Nothing can finish the session now; say so rather than hang.
            self.phase = Phase::Idle;
            self.push_log(Severity::Error, format!("stopping: {e}"));
        }
    }

    fn save(&mut self) {
        let cfg = match self.form.to_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                self.save_note = Some(Err(e));
                return;
            }
        };
        match config::save(&cfg) {
            Ok(()) => {
                self.form = settings::Form::from_config(config::get());
                self.saved = self.form.clone();
                self.config_error = None;
                let when = if matches!(self.phase, Phase::Idle) {
                    "Saved."
                } else {
                    "Saved. It applies to the next recording."
                };
                self.save_note = Some(Ok(when.into()));
            }
            Err(e) => self.save_note = Some(Err(format!("{e:#}"))),
        }
    }

    fn drain_events(&mut self) {
        loop {
            let event = match self.events_rx.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            };
            match event {
                Event::Note(Note::Info(msg)) => self.push_log(Severity::Info, msg),
                Event::Note(Note::Warning(msg)) => self.push_log(Severity::Warning, msg),
                Event::Note(Note::Download { done, total }) => {
                    self.session.download = Some((done, total));
                }
                Event::Started(started) => {
                    let Started {
                        recording,
                        rx,
                        lock,
                    } = *started;
                    self.session.download = None;
                    if let Some(w) = recording.warning {
                        self.push_log(Severity::Warning, w.to_owned());
                    }
                    self.session.session_dir = Some(recording.dir.clone());
                    self.push_log(
                        Severity::Info,
                        format!("Recording to {}", recording.dir.display()),
                    );
                    self.status_rx = Some(rx);
                    self.phase = Phase::Recording {
                        recording: Box::new(recording),
                        lock,
                        since: Instant::now(),
                    };
                    // Closed while starting: stop at once.
                    if self.quit_when_idle {
                        self.stop();
                    }
                }
                Event::StartFailed(err) => {
                    self.session.download = None;
                    self.phase = Phase::Idle;
                    self.push_log(Severity::Error, err);
                }
                Event::Finished(result) => {
                    self.phase = Phase::Idle;
                    match result {
                        Ok(dirs) => {
                            for dir in dirs {
                                self.push_log(Severity::Info, format!("Saved {}", dir.display()));
                            }
                        }
                        Err(err) => self.push_log(Severity::Error, err),
                    }
                }
                Event::Devices(result) => {
                    self.listing = false;
                    match result {
                        Ok(list) => {
                            self.devices = Some(list);
                            self.devices_error = None;
                        }
                        Err(e) => self.devices_error = Some(format!("Could not list devices: {e}")),
                    }
                }
            }
        }
    }

    fn drain_status(&mut self) {
        let Some(rx) = &self.status_rx else { return };
        let now = Instant::now();
        let mut ended = false;
        let mut batch = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(status) => batch.push(status),
                Err(TryRecvError::Empty) => break,
                // Both worker threads are gone: nothing more will arrive.
                Err(TryRecvError::Disconnected) => {
                    self.status_rx = None;
                    ended = true;
                    break;
                }
            }
        }
        for status in batch {
            self.apply_status(status, now, &mut ended);
        }
        // The writer stopped on its own (an error, or the stop flag set
        // elsewhere): finish the session as if Stop had been pressed.
        if let Phase::Recording { recording, .. } = &self.phase
            && (ended || recording.stop.stopped())
        {
            self.stop();
        }
    }

    fn apply_status(&mut self, status: Status, now: Instant, ended: &mut bool) {
        match status {
            Status::Level {
                system_rms,
                system_peak,
                mic_rms,
                mic_peak,
            } => {
                self.session.mic.update(mic_rms, mic_peak, now);
                self.session.system.update(system_rms, system_peak, now);
            }
            Status::ChunkClosed {
                path,
                duration,
                bytes,
                ..
            } => {
                self.session.chunks += 1;
                self.session.recorded += duration;
                let name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into(),
                );
                self.push_log(
                    Severity::Info,
                    format!(
                        "{name}: {:.1}s, {:.1} MB",
                        duration.as_secs_f32(),
                        bytes as f64 / 1e6
                    ),
                );
            }
            Status::Silence { in_silence } => self.session.in_silence = in_silence,
            Status::Overrun { dropped_samples } => {
                self.session.dropped = dropped_samples;
                self.push_log(
                    Severity::Error,
                    format!("Audio overrun: {dropped_samples} samples lost"),
                );
            }
            Status::Warning(msg) => self.push_log(Severity::Warning, msg),
            Status::SessionStarted { dir } => {
                self.session.idle = false;
                self.push_log(Severity::Info, format!("New session: {}", dir.display()));
                self.session.session_dir = Some(dir);
            }
            Status::SessionIdle => {
                self.session.idle = true;
                self.push_log(
                    Severity::Info,
                    "No speech for a while: session closed. The next speech starts a new one."
                        .into(),
                );
            }
            Status::Finished { .. } => *ended = true,
            Status::ChunkOpened { .. }
            | Status::ChunkDiscarded { .. }
            | Status::TranscribeStarted { .. }
            | Status::TranscribeDone { .. } => {}
            Status::Transcript { lines, .. } => {
                for line in lines {
                    if self.session.transcript.len() == TRANSCRIPT_HISTORY {
                        self.session.transcript.pop_front();
                    }
                    self.session.transcript.push_back(line);
                }
            }
            Status::TranscribeFailed { index, err } => {
                self.push_log(
                    Severity::Warning,
                    format!("Chunk {index} was not transcribed: {err}"),
                );
            }
            Status::TranscribeBacklog { pending } => self.session.backlog = pending,
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let tab = |label, page| {
            let style = if self.page == page {
                button::primary
            } else {
                button::text
            };
            button(text(label))
                .style(style)
                .on_press(Message::Show(page))
        };
        let header = row![
            text("meetrs").size(24),
            space::horizontal(),
            tab("Recorder", Page::Recorder),
            tab("Settings", Page::Settings),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let body = match self.page {
            Page::Recorder => self.recorder_view(),
            Page::Settings => self.settings_view(),
        };

        container(column![header, rule::horizontal(1), body].spacing(12))
            .padding(16)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn settings_view(&self) -> Element<'_, Message> {
        let path = config::path().map_or_else(
            |_| "~/.meetrs/config.toml".to_owned(),
            |p| p.display().to_string(),
        );
        let view = settings::view(&settings::View {
            form: &self.form,
            devices: self.devices.as_ref(),
            devices_error: self.devices_error.as_deref(),
            listing: self.listing,
            dirty: self.form != self.saved,
            saving_note: self.save_note.as_ref(),
            recording: !matches!(self.phase, Phase::Idle),
            on_edit: Message::Edit,
            on_refresh: Message::RefreshDevices,
            on_save: Message::Save,
            on_revert: Message::Revert,
        });
        let mut col = column![];
        if let Some(err) = &self.config_error {
            col = col.push(
                container(
                    text(format!("config.toml could not be loaded: {err}")).style(text::danger),
                )
                .padding(8)
                .style(container::bordered_box),
            );
        }
        col.push(view)
            .push(
                text(format!("Settings file: {path}"))
                    .size(13)
                    .style(text::secondary),
            )
            .spacing(10)
            .into()
    }

    fn recorder_view(&self) -> Element<'_, Message> {
        let (label, action, style): (&str, Option<Message>, ButtonStyle) = match self.phase {
            Phase::Idle => ("Start recording", Some(Message::Start), button::success),
            Phase::Starting => ("Starting…", None, button::secondary),
            Phase::Recording { .. } => ("Stop", Some(Message::Stop), button::danger),
            Phase::Finishing => ("Finishing…", None, button::secondary),
        };
        let mut main_button = button(text(label).size(18)).padding([10, 24]).style(style);
        if let Some(action) = action {
            main_button = main_button.on_press(action);
        }

        let phase_text = match &self.phase {
            Phase::Idle => "Not recording".to_owned(),
            Phase::Starting => match self.session.download {
                Some((done, total)) if total > 0 => {
                    format!("Downloading the speech model… {}%", done * 100 / total)
                }
                Some((done, _)) => format!("Downloading the speech model… {} MB", done / 1_000_000),
                None => "Checking the model and starting capture…".to_owned(),
            },
            Phase::Recording { since, .. } => {
                let what = if self.session.idle {
                    "idle"
                } else if self.session.in_silence {
                    "paused"
                } else {
                    "speech"
                };
                format!("Recording {} · {what}", fmt_hms(since.elapsed()))
            }
            Phase::Finishing => "Finishing transcription, compression and upload…".to_owned(),
        };

        let cfg = config::get();
        let mic_name = self.mic_label(cfg.audio.input_device());
        let inputs = text(format!(
            "Microphone: {mic_name} · System audio: {}",
            if cfg.audio.system_audio { "on" } else { "off" }
        ))
        .size(13)
        .style(text::secondary);

        let top = row![
            main_button,
            column![text(phase_text).size(16), inputs].spacing(4),
        ]
        .spacing(16)
        .align_y(Alignment::Center);

        let meters = column![
            meter_row("Microphone", self.session.mic, true),
            meter_row("System audio", self.session.system, cfg.audio.system_audio),
        ]
        .spacing(8);

        let totals = text(format!(
            "{} chunk(s) · {:.0}s recorded · transcription backlog {}{}",
            self.session.chunks,
            self.session.recorded.as_secs_f32(),
            self.session.backlog,
            if self.session.dropped > 0 {
                format!(" · {} samples dropped", self.session.dropped)
            } else {
                String::new()
            }
        ))
        .size(13)
        .style(text::secondary);

        let transcript: Element<'_, Message> = if self.session.transcript.is_empty() {
            text("The transcript appears here as each chunk is transcribed.")
                .style(text::secondary)
                .into()
        } else {
            column(
                self.session
                    .transcript
                    .iter()
                    .map(|l| text(l.as_str()).into()),
            )
            .spacing(4)
            .into()
        };
        let log = column(self.log.iter().map(|(sev, msg)| {
            let style = match sev {
                Severity::Info => text::secondary,
                Severity::Warning => text::warning,
                Severity::Error => text::danger,
            };
            text(msg.as_str()).size(13).style(style).into()
        }))
        .spacing(4);

        let panels = row![
            panel("Transcript", transcript, Length::FillPortion(3)),
            panel("Activity", log.into(), Length::FillPortion(2)),
        ]
        .spacing(12)
        .height(Length::Fill);

        column![top, meters, totals, panels].spacing(14).into()
    }

    fn mic_label(&self, configured: Option<&str>) -> String {
        let devices = self.devices.as_ref();
        let name_of = |id: &str| {
            devices
                .and_then(|l| l.devices.iter().find(|d| d.id == id))
                .map_or_else(|| id.to_owned(), |d| d.name.clone())
        };
        match configured {
            Some(id) => name_of(id),
            None => match devices.and_then(|l| l.default.as_deref()) {
                Some(id) => format!("system default ({})", name_of(id)),
                None => "system default".to_owned(),
            },
        }
    }
}

fn panel<'a>(title: &'a str, body: Element<'a, Message>, width: Length) -> Element<'a, Message> {
    container(
        column![
            text(title).size(16),
            scrollable(container(body).padding([0, 8]))
                .anchor_bottom()
                .height(Length::Fill)
                .width(Length::Fill),
        ]
        .spacing(8),
    )
    .padding(10)
    .width(width)
    .height(Length::Fill)
    .style(container::bordered_box)
    .into()
}

fn meter_row(label: &str, meter: Meter, enabled: bool) -> Element<'_, Message> {
    let db = to_dbfs(meter.rms);
    let peak_db = to_dbfs(meter.peak);
    let fraction = |db: f32| ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
    let readout = if enabled {
        format!("{db:>5.0} dB  peak {peak_db:>4.0}")
    } else {
        "off".to_owned()
    };
    let style = if peak_db >= -0.5 {
        progress_bar::danger
    } else if peak_db >= -6.0 {
        progress_bar::warning
    } else {
        progress_bar::success
    };
    row![
        text(label).width(110),
        progress_bar(0.0..=1.0, if enabled { fraction(db) } else { 0.0 })
            .girth(14)
            .style(style),
        text(readout).width(150).size(13),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

fn fmt_hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peak_holds_then_decays_to_the_current_value() {
        let t0 = Instant::now();
        let mut m = Meter::default();
        m.update(0.1, 0.8, t0);
        m.update(0.1, 0.2, t0 + Duration::from_millis(100));
        assert!((m.peak - 0.8).abs() < f32::EPSILON, "held");
        m.update(0.1, 0.2, t0 + PEAK_HOLD + Duration::from_millis(1));
        assert!((m.peak - 0.2).abs() < f32::EPSILON, "released");
    }

    #[test]
    fn elapsed_time_is_shown_as_hours_minutes_seconds() {
        assert_eq!(fmt_hms(Duration::from_secs(3725)), "01:02:05");
    }
}

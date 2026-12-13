//! Presentation of the music, timer, lights, and phone tabs.
use alloc::{rc::Rc, vec::Vec};
use core::{cell::RefCell, fmt::Write};
use jiff::{Timestamp, tz::TimeZone};

use crate::{
    home_assistant::{self, Connection, LightState, Snapshot},
    sendspin::controller::{self, Command, Track},
    timer::Countdown,
    wall_clock, wifi,
};

slint::include_modules!();

#[path = "library_ui.rs"]
mod library_ui;
#[path = "phone_ui.rs"]
mod phone_ui;

use library_ui::LibraryUi;
use phone_ui::PhoneUi;

pub struct Ui {
    screen: PlayerScreen,
    track: Track,
    track_generation: u32,
    /// Second of playback last shown, so text redraws once a second.
    shown_second: Option<i64>,
    timer: Rc<RefCell<Countdown>>,
    shown_timer_second: Option<u64>,
    shown_lights: Option<Snapshot>,
    library: LibraryUi,
    phone: PhoneUi,
    timezone: TimeZone,
    shown_clock_minute: Option<i64>,
}

impl Ui {
    pub fn new(screen: PlayerScreen) -> Self {
        screen.on_toggle_playback(|| controller::request_toggle());
        screen.on_previous_track(|| controller::request(Command::Previous));
        screen.on_next_track(|| controller::request(Command::Next));
        screen.on_volume_changed(|volume| controller::request_volume(volume.clamp(0, 100) as u8));
        let timer = Rc::new(RefCell::new(Countdown::new()));
        let adjust_timer = timer.clone();
        screen.on_timer_adjust(move |seconds| {
            crate::alarm::stop();
            adjust_timer.borrow_mut().adjust(seconds);
        });
        let toggle_timer = timer.clone();
        screen.on_timer_toggle(move || {
            let mut timer = toggle_timer.borrow_mut();
            let was_complete = timer.complete;
            timer.toggle(now_ms());
            if timer.complete && !was_complete {
                crate::alarm::start();
                log::info!("Timer alarm started");
                crate::gt911::wake();
            }
        });
        let reset_timer = timer.clone();
        screen.on_timer_reset(move || {
            crate::alarm::stop();
            reset_timer.borrow_mut().reset();
        });
        screen.on_timer_stop_alarm(|| {
            crate::alarm::stop();
            log::info!("Timer alarm stopped");
        });
        screen.on_light_toggle(|index| {
            if let Ok(index) = usize::try_from(index) {
                home_assistant::request_toggle(index);
            }
        });
        Self {
            library: LibraryUi::new(&screen),
            phone: PhoneUi::new(&screen),
            screen,
            track: Track::EMPTY,
            track_generation: u32::MAX,
            shown_second: None,
            timer,
            shown_timer_second: None,
            shown_lights: None,
            timezone: TimeZone::posix(env!("CLOCK_TZ")).unwrap_or_else(|error| {
                log::warn!("Invalid CLOCK_TZ, using UTC: {error}");
                TimeZone::UTC
            }),
            shown_clock_minute: None,
        }
    }

    pub fn update(&mut self) {
        let screen = &self.screen;
        let state = controller::state();
        screen.set_playing(state.playing);
        screen.set_can_toggle(state.allows(state.toggle()));
        screen.set_can_previous(state.allows(Command::Previous));
        screen.set_can_next(state.allows(Command::Next));
        screen.set_can_volume(state.allows(Command::Volume));
        // Leave the slider alone while a finger is on it.
        if !screen.get_volume_dragging() {
            screen.set_volume(state.volume.into());
        }

        let generation = controller::track_generation();
        if generation != self.track_generation {
            self.track_generation = generation;
            self.track = controller::track();
            self.shown_second = None;
        }
        let track = &self.track;
        let (title, subtitle) = if !state.connected {
            ("Waiting for server", "")
        } else if !track.title.as_str().is_empty() {
            (track.title.as_str(), track.artist.as_str())
        } else if state.playing {
            ("Playing", track.artist.as_str())
        } else if state.has_controls() {
            ("Ready to play", "")
        } else {
            ("Not playing", "")
        };
        set_text(screen.get_track_title(), title, |text| {
            screen.set_track_title(text)
        });
        set_text(screen.get_subtitle(), subtitle, |text| {
            screen.set_subtitle(text)
        });
        self.update_progress(state.connected);
        self.update_timer();
        self.update_lights();
        self.update_status();
        self.library.update();
        self.phone.update(&self.screen);
    }

    fn update_status(&mut self) {
        let connected = wifi::is_connected();
        if self.screen.get_wifi_connected() != connected {
            self.screen.set_wifi_connected(connected);
            if connected {
                self.library.open();
            }
        }
        let Some(minute) = wall_clock::unix_minute() else {
            return;
        };
        if self.shown_clock_minute == Some(minute) {
            return;
        }
        let Ok(timestamp) = Timestamp::from_second(minute * 60) else {
            return;
        };
        let local = self.timezone.to_datetime(timestamp);
        let mut text = ClockText::default();
        let _ = write!(text, "{:02}:{:02}", local.hour(), local.minute());
        self.screen.set_current_time(text.as_str().into());
        self.shown_clock_minute = Some(minute);
    }

    fn update_lights(&mut self) {
        let snapshot = home_assistant::snapshot();
        if self.shown_lights == Some(snapshot) {
            return;
        }
        let status = match snapshot.connection {
            Connection::Unconfigured => "Set HOME_ASSISTANT_TOKEN to connect",
            Connection::Connecting => "Connecting to Home Assistant…",
            Connection::Ready => "Home Assistant",
            Connection::AuthRejected => "Home Assistant rejected the token",
            Connection::ControlFailed => "Home Assistant could not change a light",
        };
        let screen = &self.screen;
        set_text(screen.get_lights_status(), status, |text| {
            screen.set_lights_status(text)
        });
        if self
            .shown_lights
            .is_none_or(|shown| shown.states != snapshot.states)
        {
            let tiles = home_assistant::LIGHTS
                .iter()
                .zip(snapshot.states)
                .map(|((_, label), state)| LightTileState {
                    label: (*label).into(),
                    state: match state {
                        LightState::On => "On",
                        LightState::Off => "Off",
                        LightState::Unavailable => "Unavailable",
                    }
                    .into(),
                    is_on: state == LightState::On,
                    available: state != LightState::Unavailable,
                })
                .collect::<Vec<_>>();
            screen.set_lights(tiles.as_slice().into());
        }
        self.shown_lights = Some(snapshot);
    }

    fn update_timer(&mut self) {
        let mut timer = self.timer.borrow_mut();
        let was_complete = timer.complete;
        let remaining = timer.remaining(now_ms());
        if timer.complete && !was_complete {
            self.screen.set_active_tab(1);
            crate::alarm::start();
            log::info!("Timer alarm started");
        }
        if crate::alarm::active() {
            crate::gt911::wake();
        }
        let seconds = remaining.div_ceil(1000);
        self.screen.set_timer_alarm(crate::alarm::active());
        self.screen.set_timer_running(timer.deadline.is_some());
        self.screen.set_timer_complete(timer.complete);
        self.screen.set_timer_can_start(remaining != 0);
        if self.shown_timer_second != Some(seconds) {
            self.shown_timer_second = Some(seconds);
            let mut text = ClockText::default();
            let _ = write!(text, "{:02}:{:02}", seconds / 60, seconds % 60);
            self.screen.set_timer_time(text.as_str().into());
        }
    }

    fn update_progress(&mut self, connected: bool) {
        let screen = &self.screen;
        let progress = self.track.progress.filter(|_| connected);
        screen.set_has_progress(progress.is_some());
        let Some(progress) = progress else {
            return;
        };
        let position = progress.position_at(embassy_time::Instant::now().as_micros() as i64);
        let second = position / 1000;
        if self.shown_second == Some(second) {
            return;
        }
        self.shown_second = Some(second);
        let fraction = if progress.duration_ms > 0 {
            position as f32 / progress.duration_ms as f32
        } else {
            0.0
        };
        screen.set_progress(fraction);
        screen.set_elapsed(clock_text(position).as_str().into());
        let duration = if progress.duration_ms > 0 {
            clock_text(progress.duration_ms)
        } else {
            ClockText::default()
        };
        screen.set_duration(duration.as_str().into());
    }
}

/// Replace a string property only when it differs, to avoid needless redraws.
fn set_text(current: slint::SharedString, next: &str, set: impl FnOnce(slint::SharedString)) {
    if current != next {
        set(next.into());
    }
}

/// `m:ss` or `h:mm:ss`, formatted without allocating.
#[derive(Default)]
struct ClockText {
    bytes: [u8; 16],
    len: usize,
}

impl ClockText {
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl Write for ClockText {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let end = self.len + text.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(core::fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn clock_text(milliseconds: i64) -> ClockText {
    let seconds = milliseconds.max(0) / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let mut text = ClockText::default();
    let _ = if hours > 0 {
        write!(text, "{hours}:{minutes:02}:{seconds:02}")
    } else {
        write!(text, "{minutes}:{seconds:02}")
    };
    text
}

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

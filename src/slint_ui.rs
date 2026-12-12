//! Presentation of the Sendspin transport controls.
use crate::sendspin::controller::{self, Command};

slint::include_modules!();

pub struct Ui(PlayerScreen);

impl Ui {
    pub fn new(screen: PlayerScreen) -> Self {
        screen.on_toggle_playback(|| controller::request_toggle());
        screen.on_previous_track(|| controller::request(Command::Previous));
        screen.on_next_track(|| controller::request(Command::Next));
        Self(screen)
    }

    pub fn update(&self) {
        let state = controller::state();
        self.0.set_playing(state.playing);
        self.0.set_can_toggle(state.allows(state.toggle()));
        self.0.set_can_previous(state.allows(Command::Previous));
        self.0.set_can_next(state.allows(Command::Next));
        let status = if !state.connected {
            "Waiting for Music Assistant"
        } else if state.playing {
            "Playing"
        } else if state.has_controls() {
            "Ready to play"
        } else {
            "Playback controls unavailable"
        };
        if self.0.get_status() != status {
            self.0.set_status(status.into());
        }
    }
}

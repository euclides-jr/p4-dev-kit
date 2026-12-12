//! Transport controls shared by the display and the Sendspin session.
use core::cell::Cell;

use critical_section::Mutex;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Command {
    Play,
    Pause,
    Previous,
    Next,
}

impl Command {
    const ALL: [Self; 4] = [Self::Play, Self::Pause, Self::Previous, Self::Next];

    pub fn name(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Previous => "previous",
            Self::Next => "next",
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Clone, Copy, Default)]
pub struct State {
    pub connected: bool,
    pub playing: bool,
    commands: u8,
}

impl State {
    pub fn toggle(self) -> Command {
        if self.playing {
            Command::Pause
        } else {
            Command::Play
        }
    }

    pub fn allows(self, command: Command) -> bool {
        self.connected && self.commands & command.bit() != 0
    }

    pub fn has_controls(self) -> bool {
        self.commands != 0
    }
}

static STATE: Mutex<Cell<State>> = Mutex::new(Cell::new(State {
    connected: false,
    playing: false,
    commands: 0,
}));
static COMMANDS: Channel<CriticalSectionRawMutex, Command, 4> = Channel::new();

pub fn state() -> State {
    critical_section::with(|cs| STATE.borrow(cs).get())
}

fn update<R>(f: impl FnOnce(&mut State) -> R) -> R {
    critical_section::with(|cs| {
        let state = STATE.borrow(cs);
        let mut next = state.get();
        let result = f(&mut next);
        state.set(next);
        result
    })
}

pub(super) fn set_connected(connected: bool) {
    update(|state| {
        COMMANDS.clear();
        *state = State {
            connected,
            ..State::default()
        };
    });
}

pub(super) fn set_playing(playing: bool) {
    update(|state| state.playing = playing);
}

pub(super) fn set_supported(supported: &[&str]) {
    let commands = Command::ALL
        .into_iter()
        .filter(|command| supported.contains(&command.name()))
        .fold(0, |mask, command| mask | command.bit());
    let changed = update(|state| {
        let changed = state.commands != commands;
        state.commands = commands;
        if commands == 0 {
            COMMANDS.clear();
        }
        changed
    });
    if changed {
        esp_println::println!("Sendspin controller commands: {supported:?}");
    }
}

pub fn request(command: Command) {
    critical_section::with(|cs| {
        if STATE.borrow(cs).get().allows(command) {
            let _ = COMMANDS.try_send(command);
        }
    });
}

pub fn request_toggle() {
    request(state().toggle());
}

pub(super) fn take_request() -> Option<Command> {
    COMMANDS.try_receive().ok()
}

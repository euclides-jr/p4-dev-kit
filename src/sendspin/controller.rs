//! Transport controls, group volume and now-playing metadata shared by the
//! display (core 1) and the Sendspin session (core 0).
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicU16, AtomicU32, Ordering},
};

use critical_section::Mutex;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Command {
    Play,
    Pause,
    Previous,
    Next,
    /// Group volume; sent with a value from [`take_volume_request`].
    Volume,
}

impl Command {
    const ALL: [Self; 5] = [
        Self::Play,
        Self::Pause,
        Self::Previous,
        Self::Next,
        Self::Volume,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Previous => "previous",
            Self::Next => "next",
            Self::Volume => "volume",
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
    /// Group volume (0-100) reported by the server's controller state.
    pub volume: u8,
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
    volume: 0,
    commands: 0,
}));
static COMMANDS: Channel<CriticalSectionRawMutex, Command, 4> = Channel::new();
/// Latest volume the user asked for; only the newest value matters while dragging.
static VOLUME_REQUEST: AtomicU16 = AtomicU16::new(NO_VOLUME_REQUEST);
const NO_VOLUME_REQUEST: u16 = u16::MAX;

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
    VOLUME_REQUEST.store(NO_VOLUME_REQUEST, Ordering::Relaxed);
    if !connected {
        set_track(Track::EMPTY, i64::MIN);
    }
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
            VOLUME_REQUEST.store(NO_VOLUME_REQUEST, Ordering::Relaxed);
        }
        changed
    });
    if changed {
        log::info!("Sendspin controller commands: {supported:?}");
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

pub(super) fn set_volume(volume: u8) {
    update(|state| state.volume = volume.min(100));
}

/// Ask the server to set the group volume. The display shows the new value
/// at once; the next controller state from the server confirms or corrects it.
pub fn request_volume(volume: u8) {
    let volume = volume.min(100);
    let allowed = update(|state| {
        let allowed = state.allows(Command::Volume);
        if allowed {
            state.volume = volume;
        }
        allowed
    });
    if allowed {
        VOLUME_REQUEST.store(volume.into(), Ordering::Relaxed);
    }
}

pub(super) fn take_volume_request() -> Option<u8> {
    let volume = VOLUME_REQUEST.swap(NO_VOLUME_REQUEST, Ordering::Relaxed);
    (volume != NO_VOLUME_REQUEST).then_some(volume as u8)
}

/// Longest title or artist kept, in bytes; longer text is cut at a character.
pub const TEXT_CAPACITY: usize = 160;

#[derive(Clone, Copy)]
pub struct Text {
    bytes: [u8; TEXT_CAPACITY],
    len: u8,
}

impl Text {
    pub const EMPTY: Self = Self {
        bytes: [0; TEXT_CAPACITY],
        len: 0,
    };

    pub fn new(text: &str) -> Self {
        let mut len = text.len().min(TEXT_CAPACITY);
        while !text.is_char_boundary(len) {
            len -= 1;
        }
        let mut bytes = [0; TEXT_CAPACITY];
        bytes[..len].copy_from_slice(&text.as_bytes()[..len]);
        Self {
            bytes,
            len: len as u8,
        }
    }

    pub fn as_str(&self) -> &str {
        // `new` only copies whole characters.
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

/// Track position, anchored to the local clock (`embassy_time::Instant` µs).
#[derive(Clone, Copy)]
pub struct Progress {
    pub anchor_us: i64,
    pub position_ms: i64,
    /// 0 when the duration is unknown or unlimited.
    pub duration_ms: i64,
    /// Playback rate × 1000; 0 while paused.
    pub speed: i64,
}

impl Progress {
    /// Position at local time `now_us`, per the Sendspin metadata rules.
    pub fn position_at(&self, now_us: i64) -> i64 {
        let elapsed_ms = now_us.saturating_sub(self.anchor_us) * self.speed / 1_000_000;
        let position = self.position_ms.saturating_add(elapsed_ms).max(0);
        if self.duration_ms > 0 {
            position.min(self.duration_ms)
        } else {
            position
        }
    }
}

#[derive(Clone, Copy)]
pub struct Track {
    pub title: Text,
    pub artist: Text,
    pub progress: Option<Progress>,
}

impl Track {
    pub const EMPTY: Self = Self {
        title: Text::EMPTY,
        artist: Text::EMPTY,
        progress: None,
    };
}

struct Tracks {
    current: Track,
    /// Metadata with a future timestamp, applied when its time comes.
    pending: Option<(i64, Track)>,
}

static TRACKS: Mutex<RefCell<Tracks>> = Mutex::new(RefCell::new(Tracks {
    current: Track::EMPTY,
    pending: None,
}));
/// Bumped on every metadata change so the display copies the track only then.
static TRACK_GENERATION: AtomicU32 = AtomicU32::new(0);

fn now_us() -> i64 {
    embassy_time::Instant::now().as_micros() as i64
}

/// Replace the now-playing state at local time `effective_us`. A new state
/// replaces any pending one; a current one also cancels it.
pub(super) fn set_track(track: Track, effective_us: i64) {
    let changed = critical_section::with(|cs| {
        let mut tracks = TRACKS.borrow_ref_mut(cs);
        if effective_us > now_us() {
            tracks.pending = Some((effective_us, track));
            false
        } else {
            tracks.current = track;
            tracks.pending = None;
            true
        }
    });
    if changed {
        TRACK_GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Changes whenever [`track`] would return a different value.
pub fn track_generation() -> u32 {
    let due = critical_section::with(|cs| {
        let mut tracks = TRACKS.borrow_ref_mut(cs);
        match tracks.pending {
            Some((at, track)) if at <= now_us() => {
                tracks.current = track;
                tracks.pending = None;
                true
            }
            _ => false,
        }
    });
    if due {
        TRACK_GENERATION.fetch_add(1, Ordering::Release);
    }
    TRACK_GENERATION.load(Ordering::Acquire)
}

pub fn track() -> Track {
    critical_section::with(|cs| TRACKS.borrow_ref(cs).current)
}

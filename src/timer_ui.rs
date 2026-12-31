//! The Timer tab: the satellite-agent's timers, and choosing the duration of a new one.
use alloc::rc::Rc;
use core::{cell::Cell, fmt::Write as _};

use slint::{ComponentHandle as _, Model as _, VecModel};

use super::{ClockText, PlayerScreen, TimerRow, clock_text, now_ms, set_text};
use crate::{
    alarm,
    timer::{self, Timers},
    timer_agent::{self, Command},
};

pub(super) struct TimerUi {
    rows: Rc<VecModel<TimerRow>>,
    /// Duration of the timer this panel rings for by itself.
    missed: Rc<Cell<Option<u32>>>,
    alarm: bool,
}

impl TimerUi {
    pub(super) fn new(screen: &PlayerScreen) -> Self {
        let rows = Rc::new(VecModel::default());
        screen.set_timers(rows.clone().into());
        let missed = Rc::new(Cell::new(None));

        let selected = Rc::new(Cell::new(timer::DEFAULT_SECONDS));
        let show = {
            let (screen, selected) = (screen.as_weak(), selected.clone());
            move |seconds: u32| {
                selected.set(seconds);
                if let Some(screen) = screen.upgrade() {
                    screen.set_timer_time(duration_clock(seconds).as_str().into());
                    screen.set_timer_can_start(seconds != 0);
                }
            }
        };
        show(timer::DEFAULT_SECONDS);
        screen.on_timer_adjust({
            let (show, selected) = (show.clone(), selected.clone());
            move |by| show(timer::adjust(selected.get(), by))
        });
        screen.on_timer_reset(move || show(timer::DEFAULT_SECONDS));
        screen.on_timer_start(move || {
            timer_agent::request(Command::Start {
                seconds: selected.get(),
            });
        });
        screen.on_timer_cancel(|id| with_id(id, |id| Command::Cancel { id }));
        screen.on_timer_pause(|id| with_id(id, |id| Command::Pause { id }));
        screen.on_timer_resume(|id| with_id(id, |id| Command::Resume { id }));
        screen.on_timer_stop_alarm({
            let missed = missed.clone();
            move || {
                if missed.take().is_some() {
                    alarm::stop();
                }
                timer_agent::request(Command::StopAlarm);
            }
        });
        Self {
            rows,
            missed,
            alarm: false,
        }
    }

    pub(super) fn update(&mut self, screen: &PlayerScreen) {
        let now = now_ms();
        let (timers, missed) = timer_agent::with_timers(|timers| {
            let missed = timers.take_missed(now);
            (*timers, missed)
        });
        if let Some(seconds) = missed {
            log::warn!("The satellite-agent did not ring for a {seconds} s timer: ringing here");
            self.missed.set(Some(seconds));
            alarm::start();
        }
        if timers.ringing.is_some() && self.missed.take().is_some() {
            alarm::stop(); // the agent rings after all
        }

        self.update_rows(&timers, now);
        screen.set_timer_online(timers.connected);
        let mut more = ClockText::default();
        if timers.more > 0 {
            let _ = write!(more, "+{} more", timers.more);
        }
        set_text(screen.get_timer_more(), more.as_str(), |text| {
            screen.set_timer_more(text)
        });

        let finished = timers.ringing.or(self.missed.get());
        if let Some(seconds) = finished {
            if !self.alarm {
                screen.set_active_tab(1);
                screen.set_overlay_open(false);
                log::info!("Timer alarm shown");
            }
            set_text(
                screen.get_timer_finished(),
                duration_name(seconds).as_str(),
                |text| screen.set_timer_finished(text),
            );
            crate::gt911::wake();
        }
        self.alarm = finished.is_some();
        screen.set_timer_alarm(self.alarm);
    }

    /// Change only what differs: a replaced row would drop the finger pressing its button.
    fn update_rows(&self, timers: &Timers, now: u64) {
        let mut count = 0;
        for timer in timers.list.iter().flatten() {
            let seconds = timers.left_ms(timer, now).div_ceil(1000);
            let row = TimerRow {
                id: timer.id.cast_signed(),
                name: duration_name(timer.seconds).as_str().into(),
                left: clock_text(seconds.cast_signed() * 1000).as_str().into(),
                paused: timer.paused,
            };
            match self.rows.row_data(count) {
                Some(shown) if shown == row => {}
                Some(_) => self.rows.set_row_data(count, row),
                None => self.rows.push(row),
            }
            count += 1;
        }
        while self.rows.row_count() > count {
            self.rows.remove(count);
        }
    }
}

fn with_id(id: i32, command: impl FnOnce(u32) -> Command) {
    timer_agent::request(command(id.cast_unsigned()));
}

/// `mm:ss`, for the duration being chosen.
fn duration_clock(seconds: u32) -> ClockText {
    let mut text = ClockText::default();
    let _ = write!(text, "{:02}:{:02}", seconds / 60, seconds % 60);
    text
}

/// "1 h 20 min", "90 s" as "1 min 30 s".
fn duration_name(seconds: u32) -> ClockText {
    let mut text = ClockText::default();
    let parts = [
        (seconds / 3600, "h"),
        (seconds / 60 % 60, "min"),
        (seconds % 60, "s"),
    ];
    for (value, unit) in parts.into_iter().filter(|(value, _)| *value != 0) {
        let space = if text.as_str().is_empty() { "" } else { " " };
        let _ = write!(text, "{space}{value} {unit}");
    }
    text
}

//! What the Timer tab shows. The satellite-agent on the NanoPi keeps the timers, whether they
//! were set here or by voice; between its messages this counts down by itself, so a timer that
//! ends while the agent cannot be reached still rings here.

/// Rows on the Timer tab.
pub(crate) const SHOWN: usize = 4;
pub(crate) const DEFAULT_SECONDS: u32 = 5 * 60;
pub(crate) const MAX_SECONDS: u32 = 99 * 60 + 59;
/// How long after a timer's end the agent may take to say so while it is connected.
const GRACE_MS: u64 = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timer {
    pub id: u32,
    /// The duration it was set to.
    pub seconds: u32,
    /// Time left when the agent sent it.
    pub left_ms: u32,
    pub paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timers {
    pub connected: bool,
    /// The agent's alarm is ringing, for a timer of this many seconds.
    pub ringing: Option<u32>,
    /// The timers that end first, soonest first.
    pub list: [Option<Timer>; SHOWN],
    /// Timers beyond those.
    pub more: u32,
    /// When `list` was received, in ms since boot.
    pub received: u64,
}

impl Timers {
    pub(crate) const fn new() -> Self {
        Self {
            connected: false,
            ringing: None,
            list: [None; SHOWN],
            more: 0,
            received: 0,
        }
    }

    /// Replace everything with a message from the agent.
    pub(crate) fn receive(
        &mut self,
        timers: impl IntoIterator<Item = Timer>,
        ringing: Option<u32>,
        now: u64,
    ) {
        *self = Self {
            connected: true,
            ringing,
            received: now,
            ..Self::new()
        };
        for timer in timers {
            match self.list.iter_mut().find(|slot| slot.is_none()) {
                Some(slot) => *slot = Some(timer),
                None => self.more += 1,
            }
        }
    }

    /// The timers go on, but the agent's alarm can no longer be stopped from here.
    pub(crate) fn disconnect(&mut self) {
        self.connected = false;
        self.ringing = None;
    }

    pub(crate) fn left_ms(&self, timer: &Timer, now: u64) -> u64 {
        let left = u64::from(timer.left_ms);
        if timer.paused {
            left
        } else {
            left.saturating_sub(now.saturating_sub(self.received))
        }
    }

    /// Remove a timer that ended without the agent ringing, and return its duration.
    pub(crate) fn take_missed(&mut self, now: u64) -> Option<u32> {
        let grace = if self.connected { GRACE_MS } else { 0 };
        let elapsed = now.saturating_sub(self.received);
        let slot = self.list.iter_mut().find(|slot| {
            slot.is_some_and(|timer| !timer.paused && elapsed >= u64::from(timer.left_ms) + grace)
        })?;
        slot.take().map(|timer| timer.seconds)
    }
}

/// The duration being chosen, after a step of `by` seconds.
pub(crate) fn adjust(seconds: u32, by: i32) -> u32 {
    seconds.saturating_add_signed(by).min(MAX_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn timer(id: u32, left_ms: u32) -> Timer {
        Timer {
            id,
            seconds: 60 * id,
            left_ms,
            paused: false,
        }
    }

    #[test]
    fn counts_down_between_messages_unless_paused() {
        let mut timers = Timers::new();
        let mut paused = timer(2, 9000);
        paused.paused = true;
        timers.receive([timer(1, 5000), paused], None, 1000);
        assert_eq!(timers.left_ms(&timer(1, 5000), 3500), 2500);
        assert_eq!(timers.left_ms(&timer(1, 5000), 60_000), 0);
        assert_eq!(timers.left_ms(&paused, 60_000), 9000);
    }

    #[test]
    fn keeps_the_first_rows_and_counts_the_rest() {
        let mut timers = Timers::new();
        timers.receive((1..=6).map(|id| timer(id, id * 1000)), Some(300), 0);
        assert_eq!(timers.list[3].unwrap().id, 4);
        assert_eq!((timers.more, timers.ringing), (2, Some(300)));
        timers.receive([], None, 10);
        assert_eq!(timers.list, [None; SHOWN]);
        assert_eq!((timers.more, timers.ringing), (0, None));
    }

    #[test]
    fn rings_here_only_when_the_agent_does_not() {
        let mut timers = Timers::new();
        timers.receive([timer(1, 5000), timer(2, 20_000)], None, 1000);
        assert_eq!(
            timers.take_missed(6000),
            None,
            "the agent has a moment to ring"
        );
        assert_eq!(timers.take_missed(8999), None);
        assert_eq!(timers.take_missed(9000), Some(60));
        assert_eq!(timers.take_missed(9000), None, "only once");
        timers.disconnect();
        assert_eq!(timers.take_missed(20_999), None);
        assert_eq!(
            timers.take_missed(21_000),
            Some(120),
            "at once when it is gone"
        );
    }

    #[test]
    fn a_paused_timer_never_ends() {
        let mut timers = Timers::new();
        let mut paused = timer(1, 10);
        paused.paused = true;
        timers.receive([paused], None, 0);
        timers.disconnect();
        assert_eq!(timers.take_missed(u64::MAX), None);
    }

    #[test]
    fn adjustments_are_bounded() {
        assert_eq!(adjust(30, -60), 0);
        assert_eq!(adjust(DEFAULT_SECONDS, 600), 900);
        assert_eq!(adjust(MAX_SECONDS, 60), MAX_SECONDS);
    }
}

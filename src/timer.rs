const DEFAULT_TIMER_MS: u64 = 5 * 60 * 1000;
const MAX_TIMER_MS: u64 = 99 * 60 * 1000 + 59 * 1000;

pub(crate) struct Countdown {
    selected_ms: u64,
    remaining_ms: u64,
    pub(crate) deadline: Option<u64>,
    pub(crate) complete: bool,
}

impl Countdown {
    pub(crate) fn new() -> Self {
        Self {
            selected_ms: DEFAULT_TIMER_MS,
            remaining_ms: DEFAULT_TIMER_MS,
            deadline: None,
            complete: false,
        }
    }

    pub(crate) fn remaining(&mut self, now: u64) -> u64 {
        if let Some(deadline) = self.deadline {
            self.remaining_ms = deadline.saturating_sub(now);
            if self.remaining_ms == 0 {
                self.deadline = None;
                self.complete = true;
            }
        }
        self.remaining_ms
    }

    pub(crate) fn adjust(&mut self, seconds: i32) {
        if self.deadline.is_some() {
            return;
        }
        self.remaining_ms = self
            .remaining_ms
            .saturating_add_signed(i64::from(seconds) * 1000)
            .min(MAX_TIMER_MS);
        self.selected_ms = self.remaining_ms;
        self.complete = false;
    }

    pub(crate) fn toggle(&mut self, now: u64) {
        if self.deadline.is_some() {
            self.remaining(now);
            self.deadline = None;
        } else if self.remaining_ms != 0 {
            self.complete = false;
            self.deadline = Some(now.saturating_add(self.remaining_ms));
        }
    }

    pub(crate) fn reset(&mut self) {
        self.deadline = None;
        self.remaining_ms = self.selected_ms;
        self.complete = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_pauses_resumes_and_completes_at_deadline() {
        let mut timer = Countdown::new();
        timer.toggle(1000);
        assert_eq!(timer.remaining(2100), 298_900);
        timer.toggle(2100);
        assert_eq!(timer.remaining(100_000), 298_900);
        timer.toggle(100_000);
        assert_eq!(timer.remaining(398_899), 1);
        assert!(!timer.complete);
        assert_eq!(timer.remaining(398_900), 0);
        assert!(timer.complete);
        assert!(timer.deadline.is_none());
        timer.reset();
        assert_eq!(timer.remaining(400_000), DEFAULT_TIMER_MS);
        assert!(!timer.complete);
    }

    #[test]
    fn adjustments_are_bounded_and_reset_uses_selected_duration() {
        let mut timer = Countdown::new();
        timer.adjust(-1000);
        assert_eq!(timer.remaining(0), 0);
        timer.toggle(0);
        assert!(timer.deadline.is_none());
        timer.adjust(100_000);
        assert_eq!(timer.remaining(0), MAX_TIMER_MS);
        timer.adjust(-60);
        timer.toggle(10);
        timer.adjust(60);
        timer.toggle(1010);
        timer.reset();
        assert_eq!(timer.remaining(1010), MAX_TIMER_MS - 60_000);
    }
}

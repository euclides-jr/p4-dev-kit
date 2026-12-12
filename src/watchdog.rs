//! Hang detection: a hardware watchdog for the core 0 executor, and heartbeats
//! for individual tasks on either core.
//!
//! The supervisor task (core 0) feeds TIMG1's watchdog once a second. If the
//! executor stops running tasks (a task that never yields, an endless loop, the
//! audio interrupt executor starving thread mode), stage 0 fires an interrupt
//! whose handler panics, so the crash record holds a backtrace of the code that
//! was running. If interrupts are masked too (a hang inside a critical
//! section), stage 1 resets the chip without a record; the next boot reports
//! the watchdog reset reason.
//!
//! Tasks that should make regular progress own a [`Heartbeat`]. The supervisor
//! panics naming any task whose heartbeat is older than its timeout; this is
//! also how a core 1 (display) hang is caught. A paused heartbeat (the initial
//! state) is never checked, for tasks that legitimately wait without bound,
//! such as for Wi-Fi to come back.
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU32, Ordering},
};
use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_time::{Duration, Ticker};
use esp_hal::{
    interrupt::{InterruptConfigurable, Priority},
    peripherals::TIMG1,
    timer::timg::{MwdtStage, MwdtStageAction, Wdt},
};

/// Executor stall that triggers the stage-0 interrupt (and its backtrace).
const STALL_TIMEOUT: esp_hal::time::Duration = esp_hal::time::Duration::from_secs(5);
/// Further time before stage 1 resets a CPU that cannot take the interrupt.
const RESET_TIMEOUT: esp_hal::time::Duration = esp_hal::time::Duration::from_secs(2);
/// After [`feed`] from blocking code, give stalled heartbeats time to catch up.
const GRACE_MS: u32 = 3_000;
const PAUSED: u32 = u32::MAX;

pub struct Heartbeat {
    name: &'static str,
    timeout_ms: u32,
    last_ms: AtomicU32,
}

impl Heartbeat {
    pub const fn new(name: &'static str, timeout_ms: u32) -> Self {
        Self {
            name,
            timeout_ms,
            last_ms: AtomicU32::new(PAUSED),
        }
    }

    /// Record progress; also resumes a paused heartbeat.
    pub fn beat(&self) {
        self.last_ms
            .store(now_ms().min(PAUSED - 1), Ordering::Relaxed);
    }

    /// Stop checking until the next [`beat`](Self::beat).
    pub fn pause(&self) {
        self.last_ms.store(PAUSED, Ordering::Relaxed);
    }

    fn stalled_ms(&self, now: u32) -> Option<u32> {
        let last = self.last_ms.load(Ordering::Relaxed);
        if last == PAUSED {
            return None;
        }
        // An interrupt or the other core can update the heartbeat after the
        // supervisor samples now. A signed delta also handles counter rollover.
        let age = u32::try_from(now.wrapping_sub(last) as i32).ok()?;
        (age > self.timeout_ms).then_some(age)
    }
}

/// Slint/DSI loop on core 1; draws at least every 16 ms plus a VSYNC wait.
pub static DISPLAY: Heartbeat = Heartbeat::new("display (core 1)", 5_000);
/// I2S refill loop on the audio interrupt executor; polls every millisecond.
pub static AUDIO: Heartbeat = Heartbeat::new("audio", 2_000);
/// Session loop or reconnect cycle; both are bounded by timeouts.
pub static SENDSPIN: Heartbeat = Heartbeat::new("sendspin", 60_000);
/// Sender loop, woken at least by its 10 s metrics ticker.
pub static REMOTE_LOG: Heartbeat = Heartbeat::new("remote_log", 30_000);
/// Intercom microphone capture loop, which polls every 4 ms.
pub static MIC: Heartbeat = Heartbeat::new("mic", 2_000);
static HEARTBEATS: [&Heartbeat; 5] = [&DISPLAY, &AUDIO, &SENDSPIN, &REMOTE_LOG, &MIC];

static WATCHDOG: Mutex<RefCell<Option<Wdt<TIMG1<'static>>>>> = Mutex::new(RefCell::new(None));
static GRACE_UNTIL_MS: AtomicU32 = AtomicU32::new(0);
static INTERNAL_MIN_FREE: AtomicU32 = AtomicU32::new(u32::MAX);

fn now_ms() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_millis() as u32
}

/// Start the hardware watchdog and its supervisor on the calling core (core 0).
/// Call after startup work that may block for seconds.
pub fn start(spawner: Spawner, timg1: TIMG1<'static>) {
    let mut wdt = esp_hal::timer::timg::TimerGroup::new(timg1).wdt;
    wdt.set_interrupt_handler(on_stall);
    // SAFETY: TIMG1 is owned by this watchdog; only its interrupt enable bit changes.
    unsafe { &*TIMG1::PTR }
        .int_ena()
        .modify(|_, w| w.wdt().set_bit());
    wdt.enable();
    // `enable` selects a single reset stage; replace it with interrupt, then reset.
    wdt.set_timeout(MwdtStage::Stage0, STALL_TIMEOUT);
    wdt.set_timeout(MwdtStage::Stage1, RESET_TIMEOUT);
    wdt.set_stage_action(MwdtStage::Stage0, MwdtStageAction::Interrupt);
    wdt.set_stage_action(MwdtStage::Stage1, MwdtStageAction::ResetSystem);
    wdt.feed();
    critical_section::with(|cs| WATCHDOG.borrow_ref_mut(cs).replace(wdt));
    spawner.spawn(supervise().expect("watchdog supervisor is spawned once"));
    log::info!(
        "Watchdog: executor stall {} s, reset after {} s more",
        STALL_TIMEOUT.as_secs(),
        RESET_TIMEOUT.as_secs()
    );
}

/// Feed from long blocking operations that keep the executor from running the
/// supervisor. Also suspends heartbeat checks briefly.
#[allow(dead_code)]
pub fn feed() {
    GRACE_UNTIL_MS.store(now_ms().wrapping_add(GRACE_MS), Ordering::Relaxed);
    feed_hardware();
}

fn feed_hardware() {
    critical_section::with(|cs| {
        if let Some(wdt) = WATCHDOG.borrow_ref_mut(cs).as_mut() {
            wdt.feed();
        }
    });
}

/// Lowest internal free heap seen by the supervisor (sampled once a second).
pub fn internal_min_free() -> Option<u32> {
    Some(INTERNAL_MIN_FREE.load(Ordering::Relaxed)).filter(|bytes| *bytes != u32::MAX)
}

#[embassy_executor::task]
async fn supervise() {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    loop {
        ticker.next().await;
        let now = now_ms();
        let grace = GRACE_UNTIL_MS.load(Ordering::Relaxed);
        // Signed difference handles wrap-around of the millisecond counter.
        if (grace.wrapping_sub(now) as i32) <= 0 {
            for heartbeat in HEARTBEATS {
                if let Some(age) = heartbeat.stalled_ms(now) {
                    panic!(
                        "watchdog: task `{}` made no progress for {age} ms (limit {} ms)",
                        heartbeat.name, heartbeat.timeout_ms
                    );
                }
            }
        }
        let free = esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::Internal.into());
        INTERNAL_MIN_FREE.fetch_min(free as u32, Ordering::Relaxed);
        feed_hardware();
    }
}

/// Stage 0: the supervisor has not fed the watchdog for `STALL_TIMEOUT`.
/// Panicking here records a backtrace through the interrupted code.
#[esp_hal::handler(priority = Priority::Priority3)]
fn on_stall() {
    // The RISC-V backtrace stops at the trap frame, so name the interrupted
    // instruction instead. esp-hal saves mepc before it nests interrupts and
    // restores it after, so it still holds the stuck code's PC here.
    let pc: usize;
    // SAFETY: reading a machine-mode CSR has no side effects.
    unsafe { core::arch::asm!("csrr {0}, mepc", out(reg) pc, options(nomem, nostack)) };
    panic!(
        "watchdog: core 0 executor stalled for {} s; interrupted pc=0x{pc:08x}",
        STALL_TIMEOUT.as_secs()
    );
}

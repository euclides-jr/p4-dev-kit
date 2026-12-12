//! Panic capture into LP RAM, archived to the `crashlog` flash sector at boot.
//!
//! esp-hal turns RISC-V exceptions (load/store access faults, illegal
//! instructions, ...) into panics, so they arrive here too, with `mepc` (the
//! faulting PC) in the message. Panics on either core land here; the message
//! names the core. The handler does not allocate, log, or touch flash: it
//! retains the record across a software reset, and the next boot writes it to
//! flash and reports it. Stack overflows reach it through esp-hal's stack-guard
//! watchpoint, and hangs through `watchdog`. Boot also counts resets by cause
//! since power-on.
#[path = "crash_record.rs"]
mod crash_record;

use core::{
    panic::PanicInfo,
    ptr,
    sync::atomic::{AtomicBool, Ordering, fence},
};
use crash_record::{MAGIC, RECORD_SIZE, Record};
use esp_bootloader_esp_idf::partitions::{self, PARTITION_TABLE_MAX_LEN};
use esp_hal::rtc_cntl::SocResetReason;
use esp_storage::{FlashStorage, FlashStorageError};

const LABEL: &[u8] = b"crashlog";
// Keep in sync with the `crashlog` row of partitions.csv.
const FLASH_OFFSET: u32 = 0xff_f000;
const FLASH_SIZE: u32 = 0x1000;
/// Lines carried by one UDP log record must stay below its 384-byte capacity.
const REPORT_CHUNK: usize = 280;

pub const BUILD_ID: u64 = match u64::from_str_radix(env!("FIRMWARE_BUILD_ID"), 10) {
    Ok(id) => id,
    Err(_) => panic!("FIRMWARE_BUILD_ID must be a decimal number"),
};

// Raw integer arrays accept every bit pattern, including uninitialized RTC RAM.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut PENDING: [u32; RECORD_SIZE / 4] = [0; RECORD_SIZE / 4];
/// Reset counts since power-on: magic, then one counter per `ResetCause`.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RESETS: [u32; 1 + CAUSES] = [0; 1 + CAUSES];
const RESETS_MAGIC: u32 = u32::from_le_bytes(*b"RST1");
const CAUSES: usize = 5;
static PANICKING: AtomicBool = AtomicBool::new(false);
/// The record is built here rather than on the stack: after a stack overflow
/// only the guard offset (ESP_HAL_CONFIG_STACK_GUARD_OFFSET) remains.
static mut SCRATCH: Record = Record::EMPTY;

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    if !PANICKING.swap(true, Ordering::Relaxed) {
        let backtrace = esp_backtrace::Backtrace::capture();
        let uptime = esp_hal::time::Instant::now()
            .duration_since_epoch()
            .as_micros();
        // SAFETY: only the first panic reaches this point, and nothing else
        // references SCRATCH.
        let record = unsafe { &mut *ptr::addr_of_mut!(SCRATCH) };
        record.fill(
            BUILD_ID,
            uptime,
            backtrace
                .frames()
                .iter()
                .map(|frame| frame.program_counter() as u32),
            // Both cores run firmware tasks (core 1 drives the display).
            format_args!("[{:?}] {info}", esp_hal::system::Cpu::current()),
        );
        retain(record);
        // Best effort: the record is already safe if printing faults or blocks.
        esp_println::println!("\n====================== PANIC ======================");
        esp_println::println!("{}", record.message());
        esp_println::print!("Backtrace:");
        for pc in record.frames() {
            esp_println::print!(" 0x{pc:08x}");
        }
        esp_println::println!("\nCrash record retained; rebooting");
    }
    esp_hal::system::software_reset()
}

fn retain(record: &Record) {
    let pointer = ptr::addr_of_mut!(PENDING).cast::<u32>();
    // SAFETY: only the first panic writes PENDING; boot reads it before any task
    // runs. No references to the static escape. Invalidate first and commit the
    // magic last, so a reset while copying leaves a rejected record.
    unsafe {
        pointer.write_volatile(0);
        fence(Ordering::SeqCst);
        for (index, word) in record.bytes.chunks_exact(4).enumerate().skip(1) {
            pointer
                .add(index)
                .write_volatile(u32::from_le_bytes([word[0], word[1], word[2], word[3]]));
        }
        fence(Ordering::SeqCst);
        pointer.write_volatile(u32::from_le_bytes(MAGIC));
    }
    fence(Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetCause {
    /// Power-on, or a reset that also clears RTC memory; counters start over.
    PowerOn,
    /// Software reset with a retained crash record.
    Panic,
    Watchdog,
    Brownout,
    /// Software reset without a record (OTA, espflash), deep sleep, unknown.
    Other,
}

impl ResetCause {
    fn classify(reason: Option<SocResetReason>, panicked: bool) -> Self {
        use SocResetReason::*;
        match reason {
            Some(CoreSw | Cpu0Sw) if panicked => Self::Panic,
            Some(
                CoreMwdt0 | CoreMwdt1 | CoreRtcWdt | Cpu0Mwdt0 | Cpu0Mwdt1 | Cpu0RtcWdt | SysRtcWdt
                | SysSuperWdt,
            ) => Self::Watchdog,
            Some(SysBrownOut) => Self::Brownout,
            Some(ChipPowerOn) | None => Self::PowerOn,
            Some(_) => Self::Other,
        }
    }
}

/// Count this boot; returns [boots, panics, watchdog, brownout, other].
fn count_reset(cause: ResetCause) -> [u32; CAUSES] {
    let pointer = ptr::addr_of_mut!(RESETS).cast::<u32>();
    // SAFETY: aligned RTC words, accessed only here at startup as integers.
    unsafe {
        if cause == ResetCause::PowerOn || pointer.read_volatile() != RESETS_MAGIC {
            for index in 0..=CAUSES {
                pointer.add(index).write_volatile(0);
            }
            pointer.write_volatile(RESETS_MAGIC);
        }
        let slot = match cause {
            ResetCause::PowerOn => None,
            ResetCause::Panic => Some(2),
            ResetCause::Watchdog => Some(3),
            ResetCause::Brownout => Some(4),
            ResetCause::Other => Some(5),
        };
        for index in [Some(1), slot].into_iter().flatten() {
            let counter = pointer.add(index);
            counter.write_volatile(counter.read_volatile().wrapping_add(1));
        }
        core::array::from_fn(|index| pointer.add(index + 1).read_volatile())
    }
}

enum Error {
    Partition(partitions::Error),
    Flash(&'static str, FlashStorageError),
    MissingPartition,
    InvalidLayout,
    Verification,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Partition(cause) => write!(f, "partition table: {cause:?}"),
            Self::Flash(operation, cause) => write!(f, "flash {operation}: {cause:?}"),
            Self::MissingPartition => f.write_str("no crashlog partition"),
            Self::InvalidLayout => f.write_str("unexpected crashlog partition layout"),
            Self::Verification => f.write_str("flash read-back mismatch"),
        }
    }
}

/// Archive a retained panic and report the stored one. Call once at startup,
/// before tasks start and before OTA takes ownership of the flash.
#[inline(never)]
pub fn boot(flash: &mut FlashStorage<'_>) {
    let reason = esp_hal::rtc_cntl::reset_reason(esp_hal::system::Cpu::ProCpu);
    let mut bytes = [0; RECORD_SIZE];
    let pointer = ptr::addr_of!(PENDING).cast::<u32>();
    for (index, word) in bytes.chunks_exact_mut(4).enumerate() {
        // SAFETY: aligned RTC words read as integers before any task can panic;
        // decode validates magic, checksum, bounds, and UTF-8.
        let value = unsafe { pointer.add(index).read_volatile() };
        word.copy_from_slice(&value.to_le_bytes());
    }
    let pending = Record::decode(bytes);
    let cause = ResetCause::classify(reason, pending.is_some());
    let [boots, panics, watchdogs, brownouts, other] = count_reset(cause);
    log::info!(
        "Boot: build={BUILD_ID} reset={reason:?} ({cause:?}); since power-on: boots={boots} panics={panics} watchdog={watchdogs} brownout={brownouts} other={other}"
    );
    if cause == ResetCause::Watchdog {
        log::warn!(
            "Watchdog reset without a panic: the CPU hung with interrupts masked (critical section or interrupt handler)"
        );
    }
    match archive(flash, pending.as_ref()) {
        Ok(Some(stored)) => report(pending.is_some(), &stored),
        Ok(None) => log::info!("Crash log: empty"),
        Err(error) => {
            log::error!("Crash log unavailable: {error}; USB-flash partitions.csv");
            if let Some(record) = pending.as_ref() {
                report(true, record);
            }
        }
    }
}

/// Returns the record now stored in flash, if any.
#[inline(never)]
fn archive(
    flash: &mut FlashStorage<'_>,
    pending: Option<&Record>,
) -> Result<Option<Record>, Error> {
    check_layout(flash)?;
    // These aligned records live on the internal CPU stack, never in PSRAM.
    let mut stored = Record {
        bytes: [0; RECORD_SIZE],
    };
    flash
        .read_nor(FLASH_OFFSET, &mut stored.bytes)
        .map_err(|cause| Error::Flash("read", cause))?;
    if let Some(record) = pending {
        if stored.bytes != record.bytes {
            flash
                .erase(FLASH_OFFSET, FLASH_OFFSET + FLASH_SIZE)
                .map_err(|cause| Error::Flash("erase", cause))?;
            flash
                .write_nor(FLASH_OFFSET, &record.bytes)
                .map_err(|cause| Error::Flash("write", cause))?;
            flash
                .read_nor(FLASH_OFFSET, &mut stored.bytes)
                .map_err(|cause| Error::Flash("read-back", cause))?;
            if stored.bytes != record.bytes {
                return Err(Error::Verification);
            }
        }
        // SAFETY: clear only the commit word, and only after read-back matched.
        // A failed write keeps the RTC copy for the next boot to retry.
        unsafe {
            ptr::addr_of_mut!(PENDING).cast::<u32>().write_volatile(0);
        }
    }
    Ok(Record::decode(stored.bytes))
}

/// Refuse to write unless `crashlog` is exactly where this firmware expects it
/// and no other partition overlaps it.
fn check_layout(flash: &mut FlashStorage<'_>) -> Result<(), Error> {
    let mut table = [0; PARTITION_TABLE_MAX_LEN];
    let table = partitions::read_partition_table(flash, &mut table).map_err(Error::Partition)?;
    let mut found = false;
    for index in 0..table.len() {
        let entry = table.get_partition(index).map_err(Error::Partition)?;
        let label = entry.label();
        if label.starts_with(LABEL) && label.get(LABEL.len()).is_none_or(|b| *b == 0) {
            if entry.raw_type() != 1
                || entry.raw_subtype() != 6
                || entry.offset() != FLASH_OFFSET
                || entry.len() != FLASH_SIZE
                || found
            {
                return Err(Error::InvalidLayout);
            }
            found = true;
        } else if entry.offset() < FLASH_OFFSET + FLASH_SIZE
            && u64::from(entry.offset()) + u64::from(entry.len()) > u64::from(FLASH_OFFSET)
        {
            return Err(Error::InvalidLayout);
        }
    }
    if found {
        Ok(())
    } else {
        Err(Error::MissingPartition)
    }
}

/// Log the record in lines short enough for the UDP logger.
/// Decode the backtrace on the host with `tools/decode_crash.py`.
fn report(new: bool, record: &Record) {
    let current = if record.build() == BUILD_ID {
        "this build"
    } else {
        "an older build"
    };
    let kind = if new { "NEW crash" } else { "Stored crash" };
    log::warn!(
        "{kind}: build={} ({current}) uptime_us={}",
        record.build(),
        record.uptime_us()
    );
    let mut frames = crate::log_line::Record::new();
    for pc in record.frames() {
        let _ = core::fmt::Write::write_fmt(&mut frames, format_args!(" 0x{pc:08x}"));
    }
    log::warn!("Crash backtrace:{}", frames.as_str());
    // One log line per message line, split again to fit a UDP record. The
    // `+` marks a continuation of the previous line (see tools/decode_crash.py).
    let mut part = 1;
    for line in record.message().lines().filter(|line| !line.is_empty()) {
        let mut start = 0;
        loop {
            let mut end = (start + REPORT_CHUNK).min(line.len());
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            let marker = if start == 0 { ' ' } else { '+' };
            log::warn!("Crash message[{part}]:{marker}{}", &line[start..end]);
            part += 1;
            start = end;
            if start >= line.len() {
                break;
            }
        }
    }
}

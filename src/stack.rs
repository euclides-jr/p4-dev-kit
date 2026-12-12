//! Main-stack high-water mark. All Embassy tasks and interrupt handlers run on
//! this stack on core 0, so its deepest use covers the whole firmware except
//! core 1, whose display executor runs on its own `DISPLAY_STACK` in `board.rs`.
//!
//! `paint` fills the unused stack with a pattern at boot; `unused_bytes` counts
//! how much of it, above the overflow guard, was never written since.
use core::ptr::addr_of;

const PATTERN: u32 = 0x5A5A_A5A5;
/// Left untouched below the caller's frame while painting.
const MARGIN: usize = 1024;

unsafe extern "C" {
    static _stack_start_cpu0: u32;
    static __stack_chk_guard: u32;
}

/// Lowest stack address that can be used without hitting the overflow guard.
fn usable_bottom() -> usize {
    addr_of!(__stack_chk_guard) as usize + 4
}

/// Bytes between the overflow guard and the top of the main stack.
pub fn usable_bytes() -> usize {
    addr_of!(_stack_start_cpu0) as usize - usable_bottom()
}

/// Call first thing in `main`, before interrupts are enabled.
#[inline(never)]
pub fn paint() {
    let marker = 0u8;
    let below_frame = (addr_of!(marker) as usize - MARGIN) & !3;
    let mut address = usable_bottom();
    while address < below_frame {
        // SAFETY: the region between the guard and the current frame (less a
        // margin) is unused stack: nothing lives below the active frame yet.
        unsafe { (address as *mut u32).write_volatile(PATTERN) };
        address += 4;
    }
}

/// Bytes above the overflow guard that have never been used since `paint`.
pub fn unused_bytes() -> usize {
    let top = addr_of!(_stack_start_cpu0) as usize;
    let mut address = usable_bottom();
    // SAFETY: reads aligned words inside the main stack region; any value is valid.
    while address < top && unsafe { (address as *const u32).read_volatile() } == PATTERN {
        address += 4;
    }
    address - usable_bottom()
}

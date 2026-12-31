//! Early entry for the finite CH592 radio examples.

/// # Safety
/// Call once during reset startup, before HAL initialization and before
/// configuring any peripheral interrupt source or DMA. The interval from
/// aligned _ebss up to the current SP must be unused. Global interrupts
/// may already be enabled by the runtime. The watermark covers stack use
/// after painting, including any later interrupt handlers.
#[inline(always)]
pub unsafe fn startup() {
    // Leave a stack watermark for SWD inspection after the finite run. The
    // linker leaves this interval unused and the loop never touches this frame.
    unsafe {
        core::arch::asm!(
            "la {ptr}, _ebss",
            "addi {ptr}, {ptr}, 3",
            "andi {ptr}, {ptr}, -4",
            "li {mark}, 0x5aa55aa5",
            "2:",
            "bgeu {ptr}, sp, 3f",
            "sw {mark}, 0({ptr})",
            "addi {ptr}, {ptr}, 4",
            "j 2b",
            "3:",
            ptr = out(reg) _,
            mark = out(reg) _,
            options(nostack),
        );
    }
}

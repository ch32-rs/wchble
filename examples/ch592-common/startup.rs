//! Early entry for the finite CH592 radio examples.
/// Call once at entry, before HAL initialization or enabling interrupts.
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

    // CH592 is QingKe V4C. The HAL selects the V3C runtime, which writes
    // CORECFGR 0x25; with that value a CSR 0x800 mask leaves mstatus.MIE set.
    // Vendor startup writes 0x1f, and then the same mask clears MIE.
    unsafe {
        core::arch::asm!("csrw 0xbc0, {0}", in(reg) 0x1fu32);
    }
}

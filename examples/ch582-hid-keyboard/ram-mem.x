/* Compiler-generated PDU copies are on the same deadline as the radio code.
 * Extend qingke-rt's contiguous startup copy, rather than override memcpy. */
SECTIONS
{
    .highcode_mem : ALIGN(4)
    {
        *(.text.memcpy .text.memset)
        *(.text.*compiler_builtins*3mem6memcpy)
        *(.text.*compiler_builtins*3mem6memset)
        . = ALIGN(4);
        _highcode_vma_end = .;
    } >RAM AT>FLASH
}
INSERT AFTER .highcode;

/* Keep the SRAM gap above the measured LESC pairing peak. With p256-min and
 * thin LTO, the verified secure+accept-control firmware used 12,064 bytes of
 * its 15,303-byte gap, leaving 3,239 bytes. Require at least 14,500 bytes
 * (~2.4 KiB above that peak). build.rs passes this script before link.x, so
 * LLD can resolve both symbols. */
ASSERT(_stack_start - _ebss >= 14500, "CH582 hid-keyboard SRAM stack gap below 14,500 B");
/* The split-runner keyboard fixture has a deeper pairing path. */
ASSERT(!DEFINED(__volatile_peer) || _stack_start - _ebss >= 17000,
       "CH582 volatile keyboard SRAM stack gap below 17,000 B");

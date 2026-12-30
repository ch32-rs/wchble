/* Hot code must sit in the zero-wait part of flash: on this board code above
 * the 128K boundary runs ~20x slower per loop iteration. The default script
 * appends `.highcode` after `.text`, which puts it past that boundary. */
SECTIONS
{
    .highcode_low : ALIGN(4)
    {
        *(.highcode .highcode.*)
        *(.text.memcpy .text.memset)
        *(.text.*compiler_builtins*3mem*)
        *(.text.*6wchble2ll*)
        *(.text.*wchble..ll*)
        *(.text.*6wchble2rf*)
        *(.text.*wchble..rf*)
        *(.text.*6wchble3hci10peripheral*)
        *(.text.*6wchble3hci10connection*)
        *(.text.*6wchble3hci4link*)
        *(.text.*6wchble3hci6runner*admit_connection*)
        *(.text.*6wchble4time*)
        . = ALIGN(4);
    } >FLASH AT>FLASH

    ASSERT(ADDR(.highcode_low) + SIZEOF(.highcode_low) <= 0x20000,
           ".highcode_low exceeds CH32V208 128 KiB zero-wait flash")

    /* The bond store owns 0x70000..0x70400. A growing image that links over
     * it would let a bond save erase or overwrite application bytes. */
    ASSERT(_data_lma + SIZEOF(.data) <= 0x70000,
           "image overlaps the bond slots at 0x70000")
}
INSERT BEFORE .text;

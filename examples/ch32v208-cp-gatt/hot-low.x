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
        . = ALIGN(4);
    } >FLASH AT>FLASH

    /* The bond store owns 0x70000..0x70400. A growing image that links over
     * it would let a bond save erase or overwrite application bytes. */
    ASSERT(_data_lma + SIZEOF(.data) <= 0x70000,
           "image overlaps the bond slots at 0x70000")
}
INSERT BEFORE .text;

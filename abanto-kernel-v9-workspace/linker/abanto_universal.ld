ENTRY(abanto_polyglot_entry)

SECTIONS
{
    . = 0x00200000;

    .akb_header ALIGN(64) : {
        KEEP(*(.akb_header))
    }

    .text.boot ALIGN(16) : {
        KEEP(*(.text.boot))
    }

    .text ALIGN(4096) : {
        *(.text .text.*)
    }

    .rodata ALIGN(4096) : {
        *(.rodata .rodata.*)
    }

    .data ALIGN(4096) : {
        *(.data .data.*)
    }

    .bss ALIGN(4096) (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }

    /DISCARD/ : {
        *(.eh_frame*)
        *(.comment*)
        *(.note*)
    }
}

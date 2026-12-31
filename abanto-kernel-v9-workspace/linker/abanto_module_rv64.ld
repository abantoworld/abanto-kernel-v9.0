OUTPUT_FORMAT(elf64-littleriscv)

PHDRS
{
    text    PT_LOAD    FLAGS(5);
    rodata  PT_LOAD    FLAGS(4);
    data    PT_LOAD    FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(4);
}

SECTIONS
{
    . = 0x0;

    .text : ALIGN(CONSTANT(MAXPAGESIZE)) {
        KEEP(*(.text.entry))
        *(.text .text.*)
    } :text

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .rodata : ALIGN(CONSTANT(MAXPAGESIZE)) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } :rodata

    .dynamic : ALIGN(8) { *(.dynamic) } :rodata :dynamic
    .rela.dyn : ALIGN(8) { *(.rela .rela.*) } :rodata

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .data.rel.ro : ALIGN(8) { *(.data.rel.ro .data.rel.ro.*) } :data
    .got : ALIGN(8) { *(.got .got.*) } :data
    .got.plt : ALIGN(8) { *(.got.plt) } :data

    .data : ALIGN(CONSTANT(MAXPAGESIZE)) {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } :data

    .bss : ALIGN(CONSTANT(MAXPAGESIZE)) {
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment*)
    }
}

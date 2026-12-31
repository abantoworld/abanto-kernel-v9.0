OUTPUT_FORMAT(elf64-x86-64)
ENTRY(abanto_limine_entry)

PHDRS
{
    limine_requests PT_LOAD    FLAGS(6); /* R + W */
    text            PT_LOAD    FLAGS(5); /* R + X */
    rodata          PT_LOAD    FLAGS(4); /* R */
    data            PT_LOAD    FLAGS(6); /* R + W */
    dynamic         PT_DYNAMIC FLAGS(4); /* R */
}

SECTIONS
{
    . = 0xffffffff80000000;

    .limine_requests : ALIGN(CONSTANT(MAXPAGESIZE)) {
        KEEP(*(.limine_reqs_start))
        KEEP(*(.limine_reqs))
        KEEP(*(.limine_reqs_end))
    } :limine_requests

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .text : ALIGN(CONSTANT(MAXPAGESIZE)) {
        KEEP(*(.text.boot))
        *(.text .text.*)
    } :text

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .akb_header : ALIGN(64) {
        KEEP(*(.akb_header))
    } :rodata

    .rodata : ALIGN(CONSTANT(MAXPAGESIZE)) {
        *(.rodata .rodata.*)
    } :rodata

    .dynamic : ALIGN(8) { *(.dynamic) } :rodata :dynamic
    .rela.dyn : ALIGN(8) { *(.rela .rela.*) } :rodata

    . = ALIGN(CONSTANT(MAXPAGESIZE));

    .data.rel.ro : ALIGN(8) { *(.data.rel.ro .data.rel.ro.*) } :data
    .got : ALIGN(8) { *(.got .got.*) } :data
    .got.plt : ALIGN(8) { *(.got.plt) } :data

    .data : ALIGN(CONSTANT(MAXPAGESIZE)) {
        *(.data .data.*)
    } :data

    .bss : ALIGN(CONSTANT(MAXPAGESIZE)) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    } :data

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment*)
    }
}

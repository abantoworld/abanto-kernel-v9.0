OUTPUT_FORMAT(elf64-littleriscv)
ENTRY(efi_main)

PHDRS
{
    text    PT_LOAD    FLAGS(5);
    rodata  PT_LOAD    FLAGS(4);
    data    PT_LOAD    FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(4);
}

SECTIONS
{
    . = 0x1000;

    .text : ALIGN(0x1000) {
        *(.text .text.*)
    } :text

    . = ALIGN(0x1000);

    .rodata : ALIGN(0x1000) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } :rodata

    .dynamic : ALIGN(8) { *(.dynamic) } :rodata :dynamic
    .rela.dyn : ALIGN(8) { *(.rela .rela.*) } :rodata

    . = ALIGN(0x1000);

    .data.rel.ro : ALIGN(8) { *(.data.rel.ro .data.rel.ro.*) } :data
    .got : ALIGN(8) { *(.got .got.*) } :data
    .got.plt : ALIGN(8) { *(.got.plt) } :data

    .data : ALIGN(0x1000) {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } :data

    .bss : ALIGN(0x1000) {
        __bss_start = .;
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        __bss_end = .;
    } :data

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.comment*)
    }
}

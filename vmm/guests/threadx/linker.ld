/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
ENTRY(_start)

MEMORY {
    RAM (rwx) : ORIGIN = 0x72000000, LENGTH = 64M
}

PHDRS {
    code PT_LOAD FLAGS(5);
    data PT_LOAD FLAGS(6);
}

SECTIONS {
    .text : {
        KEEP(*(.text.boot))
        *(.text.vectors)
        *(.text .text.*)
        *(.rodata .rodata.*)
    } > RAM :code

    .data ALIGN(16) : {
        *(.data .data.*)
    } > RAM :data

    .bss ALIGN(16) (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    } > RAM :data

    .stacks ALIGN(16) (NOLOAD) : {
        . += 16K;
        __system_stack_top = .;
        . += 4K;
        __exception_stack_top = .;
    } > RAM :data

    /DISCARD/ : {
        *(.comment .note* .eh_frame*)
    }
}

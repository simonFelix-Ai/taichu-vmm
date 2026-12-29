/*
 * Taichu EL2 bare-metal linker script for QEMU virt and RK3588 RAM boot.
 * Load/execution base: 0x4020_0000.
 */

ENTRY(_start)

SECTIONS
{
    . = 0x40200000;
    __kernel_start = .;

    .text ALIGN(4096) : {
        __text_start = .;
        KEEP(*(.text.image_header))
        KEEP(*(.text.boot))
        *(.text.vectors)
        *(.text .text.*)
    }

    .rodata ALIGN(4096) : {
        __rodata_start = .;
        *(.rodata .rodata.*)
    }

    .taichu_boot_config : {
        KEEP(*(.taichu_boot_config))
    }

    .data ALIGN(4096) : {
        __data_start = .;
        *(.data .data.*)
    }

    .bss ALIGN(4096) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    . = ALIGN(4096);
    __kernel_end = .;
    __kernel_image_size = __kernel_end - __kernel_start;
    __boot_stack_top = TAICHU_BOOT_STACKS + 65536;
    ASSERT(__kernel_end <= 0x42000000, "EL2 image overlaps the Stage-2 frame pool")

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}

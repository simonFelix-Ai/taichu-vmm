.section .text.boot, "ax"
.globl _start
_start:
    msr daifset, #0xf

    /* Enable FP/SIMD (CPACR_EL1.FPEN = 0b11) for EL1/EL0 */
    mov x0, #(3 << 20)
    msr cpacr_el1, x0
    isb

    /* Setup SP_EL0 and SP_EL1 stacks inside FreeRTOS RAM */
    msr spsel, #0
    ldr x0, =__el0_stack_top
    mov sp, x0

    msr spsel, #1
    ldr x0, =__el1_stack_top
    mov sp, x0

    /* Zero .bss */
    ldr x0, =__bss_start
    ldr x1, =__bss_end
1:
    cmp x0, x1
    b.hs 2f
    str xzr, [x0], #8
    b 1b
2:
    dsb sy

    /* Install FreeRTOS EL1 vector table */
    ldr x0, =_freertos_vector_table
    msr vbar_el1, x0
    isb

    bl main

_el1_hang:
    wfi
    b _el1_hang

.macro vec_branch target
.balign 128
    b \target
.endm

.section .text
.balign 2048
.globl _freertos_vector_table
_freertos_vector_table:
    /* Current EL with SP_EL0 */
    vec_branch FreeRTOS_SWI_Handler
    vec_branch FreeRTOS_IRQ_Handler
    vec_branch _el1_hang
    vec_branch _el1_hang

    /* Current EL with SP_ELx */
    vec_branch FreeRTOS_SWI_Handler
    vec_branch FreeRTOS_IRQ_Handler
    vec_branch _el1_hang
    vec_branch _el1_hang

    /* Lower EL AArch64 */
    vec_branch _el1_hang
    vec_branch _el1_hang
    vec_branch _el1_hang
    vec_branch _el1_hang

    /* Lower EL AArch32 */
    vec_branch _el1_hang
    vec_branch _el1_hang
    vec_branch _el1_hang
    vec_branch _el1_hang

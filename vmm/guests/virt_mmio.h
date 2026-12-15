/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
#ifndef TAICHU_GUEST_VIRT_MMIO_H
#define TAICHU_GUEST_VIRT_MMIO_H

#include <stdint.h>

/* Use single-register accesses without base writeback so a Stage-2 fault
 * supplies the instruction syndrome required by the virtual device handler.
 */
static inline uint32_t guest_mmio_read32(uintptr_t address) {
    uint32_t value;
    __asm__ volatile("ldr %w0, [%1]" : "=r"(value) : "r"(address) : "memory");
    return value;
}

static inline void guest_mmio_write32(uintptr_t address, uint32_t value) {
    __asm__ volatile("str %w0, [%1]" :: "r"(value), "r"(address) : "memory");
}

static inline void guest_mmio_write64(uintptr_t address, uint64_t value) {
    __asm__ volatile("str %0, [%1]" :: "r"(value), "r"(address) : "memory");
}

#endif

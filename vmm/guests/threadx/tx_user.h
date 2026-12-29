/* SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial */
#ifndef TAICHU_THREADX_USER_H
#define TAICHU_THREADX_USER_H

/* Match the FreeRTOS demo's virtual timer rate. */
#define TX_TIMER_TICKS_PER_SECOND 100
/* Resolve tick expirations before IRQ return, as the FreeRTOS demo does. */
#define TX_TIMER_PROCESS_IN_ISR
#define TX_ENABLE_WFI

#endif

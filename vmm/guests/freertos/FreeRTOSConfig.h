#ifndef FREERTOS_CONFIG_H
#define FREERTOS_CONFIG_H

#define configUSE_PREEMPTION                    1
#ifdef RK3588_QUALIFY
#define configTICK_RATE_HZ                      1000
#define configUSE_IDLE_HOOK                     1
#else
#define configTICK_RATE_HZ                      100
#define configUSE_IDLE_HOOK                     0
#endif
#define configMAX_PRIORITIES                    8
#define configMINIMAL_STACK_SIZE                512
#define configTOTAL_HEAP_SIZE                   (64 * 1024)
#define configMAX_TASK_NAME_LEN                 16
#define configUSE_16_BIT_TICKS                  0
#define configIDLE_SHOULD_YIELD                 1
#define configUSE_TASK_NOTIFICATIONS            1
#define configUSE_MUTEXES                       1
#define configUSE_TIMERS                        0
#define configUSE_PORT_OPTIMISED_TASK_SELECTION 0
#define configSUPPORT_DYNAMIC_ALLOCATION        1
#define configSUPPORT_STATIC_ALLOCATION         0
#define configAPPLICATION_ALLOCATED_HEAP        0
#define configCHECK_FOR_STACK_OVERFLOW          0
#define configUSE_TICK_HOOK                     0
#define configUSE_MALLOC_FAILED_HOOK            0

#define configUNIQUE_INTERRUPT_PRIORITIES       32
#define configMAX_API_CALL_INTERRUPT_PRIORITY   18

#define INCLUDE_vTaskDelay                      1
#define INCLUDE_uxTaskGetNumberOfTasks          1

#ifndef __ASSEMBLER__
extern void vConfigureTickInterrupt(void);
#endif
#define configSETUP_TICK_INTERRUPT()            vConfigureTickInterrupt()
#define configCLEAR_TICK_INTERRUPT()

#endif /* FREERTOS_CONFIG_H */

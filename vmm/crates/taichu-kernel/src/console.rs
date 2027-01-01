// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Early and runtime EL2 serial console and guest vPL011 TX forwarder.

use core::fmt::{self, Write};

#[cfg(not(feature = "rk3588"))]
use taichu_arch::uart::Pl011Uart as PhysicalUart;
#[cfg(feature = "rk3588")]
use taichu_arch::uart::Uart8250 as PhysicalUart;
use taichu_arch::uart::{ConsoleWriter, SerialConsole};
use taichu_arch::PhysAddr;
use taichu_core::IrqSafeSpinLock;

static CONSOLE: IrqSafeSpinLock<Option<PhysicalUart>> = IrqSafeSpinLock::new(None);

/// Initializes the physical UART console for EL2 output.
///
/// # Safety
/// The platform UART must be mapped. On RK3588 the firmware sets its pinmux and baud rate.
pub unsafe fn init() {
    let base = PhysAddr::new(crate::platform::UART_BASE);
    #[cfg(not(feature = "rk3588"))]
    // SAFETY: The platform UART address is identity mapped.
    let mut uart = unsafe { PhysicalUart::new(base, 24_000_000, 115_200) };
    #[cfg(not(feature = "rk3588"))]
    uart.init();

    #[cfg(feature = "rk3588")]
    // SAFETY: UART2 uses 32-bit accesses at four-byte register offsets.
    let mut uart = unsafe { PhysicalUart::new(base, 24_000_000, 1_500_000, 2, true) };
    #[cfg(feature = "rk3588")]
    uart.disable_rx_irq();

    *CONSOLE.lock() = Some(uart);
}

/// Writes a single byte to the physical console (translating `\n` -> `\r\n`).
#[allow(dead_code)]
pub fn putc(byte: u8) {
    let mut guard = CONSOLE.lock();
    if let Some(uart) = guard.as_mut() {
        if byte == b'\n' {
            uart.putc(b'\r');
        }
        uart.putc(byte);
    }
}

/// Callback registered on guest `Vpl011::set_tx_hook` to forward guest MMIO/hypercall TX.
#[cfg(not(feature = "dual-os"))]
pub fn guest_pl011_tx_hook(byte: u8) {
    putc(byte);
}

#[cfg(feature = "dual-os")]
static FOCUSED_VM: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "dual-os")]
struct LineBuffer {
    buf: [u8; 256],
    len: usize,
}

#[cfg(feature = "dual-os")]
impl LineBuffer {
    const fn new() -> Self {
        Self {
            buf: [0; 256],
            len: 0,
        }
    }
}

#[cfg(feature = "dual-os")]
static GUEST_LINE_BUFFERS: [IrqSafeSpinLock<LineBuffer>; 2] = [
    IrqSafeSpinLock::new(LineBuffer::new()),
    IrqSafeSpinLock::new(LineBuffer::new()),
];

#[cfg(all(feature = "rk3588", feature = "dual-os"))]
static LINUX_TX: IrqSafeSpinLock<LineBuffer> = IrqSafeSpinLock::new(LineBuffer::new());

/// Enables RX interrupt generation on the physical console.
#[cfg(feature = "dual-os")]
pub fn enable_physical_rx_irq() {
    let mut guard = CONSOLE.lock();
    if let Some(uart) = guard.as_mut() {
        uart.enable_rx_irq();
    }
}

/// Non-blocking read of one byte from the physical RX FIFO.
#[cfg(feature = "dual-os")]
pub fn try_getc_physical() -> Option<u8> {
    let mut guard = CONSOLE.lock();
    guard.as_mut().and_then(|uart| uart.try_getc())
}

/// Writes a raw byte directly to the physical console without LF->CRLF translation.
#[cfg(feature = "dual-os")]
pub fn putc_raw(byte: u8) {
    let mut guard = CONSOLE.lock();
    if let Some(uart) = guard.as_mut() {
        uart.putc(byte);
    }
}

/// Returns the currently focused VM index for serial input (`0` = Linux).
#[cfg(feature = "dual-os")]
pub fn focused_vm() -> usize {
    FOCUSED_VM.load(core::sync::atomic::Ordering::Acquire)
}

/// Changes serial input focus to Linux (0), or to a running managed guest (1 or 2).
#[cfg(feature = "dual-os")]
pub fn set_focus(index: usize) {
    FOCUSED_VM.store(index, core::sync::atomic::Ordering::Release);
    if index == 0 {
        crate::kprintln!("\n[TAICHU-MUX] Input focus -> VM0 (dom0-linux; Ctrl+] switches)");
    } else {
        crate::kprintln!(
            "\n[TAICHU-MUX] Input focus -> guest slot {} (Ctrl+] switches)",
            index + 1
        );
    }
}

/// Drops buffered console output from the previous guest in the slot.
#[cfg(feature = "dual-os")]
pub fn detach_slot(cpu: usize) {
    let index = cpu - 1;
    if focused_vm() == index {
        set_focus(0);
    }
    GUEST_LINE_BUFFERS[index - 1].lock().len = 0;
}

/// TX hook for VM 0 (`dom0-linux`): raw pass-through for immediate BusyBox shell echo.
#[cfg(feature = "dual-os")]
pub fn vm0_pl011_tx_hook(byte: u8) {
    #[cfg(feature = "rk3588")]
    {
        // A PL011 data write enqueues one byte under the VM lock. Its trap
        // drains after releasing that lock, even during Linux panic output.
        let mut tx = LINUX_TX.lock();
        let index = tx.len;
        if index < tx.buf.len() {
            tx.buf[index] = byte;
            tx.len += 1;
        }
    }
    #[cfg(not(feature = "rk3588"))]
    putc_raw(byte);
}

#[cfg(all(feature = "rk3588", feature = "dual-os"))]
pub fn flush_linux_tx() {
    if LINUX_TX.lock().len == 0 {
        return;
    }
    let mut console = CONSOLE.lock();
    let Some(uart) = console.as_mut() else { return };
    let tx = core::mem::replace(&mut *LINUX_TX.lock(), LineBuffer::new());
    for &byte in &tx.buf[..tx.len] {
        uart.putc(byte);
    }
}

/// TX hook for VM 1 (`freertos-vm1`): raw when focused, line-buffered when backgrounded.
#[cfg(feature = "dual-os")]
pub fn vm1_pl011_tx_hook(byte: u8) {
    managed_guest_tx(1, byte);
}

#[cfg(feature = "dual-os")]
pub fn vm2_pl011_tx_hook(byte: u8) {
    managed_guest_tx(2, byte);
}

#[cfg(feature = "dual-os")]
fn managed_guest_tx(index: usize, byte: u8) {
    if focused_vm() == index {
        putc_raw(byte);
        return;
    }
    let mut lb = GUEST_LINE_BUFFERS[index - 1].lock();
    if byte == b'\r' {
        return;
    }
    if lb.len < lb.buf.len() {
        let idx = lb.len;
        lb.buf[idx] = byte;
        lb.len += 1;
    }
    if byte == b'\n' || lb.len >= lb.buf.len() {
        let mut guard = CONSOLE.lock();
        if let Some(uart) = guard.as_mut() {
            for &b in &lb.buf[..lb.len] {
                if b == b'\n' {
                    uart.putc(b'\r');
                }
                uart.putc(b);
            }
        }
        lb.len = 0;
    }
}

/// Prints formatted output to the EL2 console under an IRQ-safe spinlock.
pub fn _print(args: fmt::Arguments<'_>) {
    let mut guard = CONSOLE.lock();
    if let Some(uart) = guard.as_mut() {
        let _ = ConsoleWriter(uart).write_fmt(args);
    }
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::kprint!("\n")
    };
    ($($arg:tt)*) => {
        $crate::kprint!("{}\n", format_args!($($arg)*))
    };
}

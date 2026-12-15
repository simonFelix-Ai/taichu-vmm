// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Serial Console abstraction (`SerialConsole`) and PL011 / 8250-16550 UART MMIO drivers.

use core::fmt;
use core::ptr::{read_volatile, write_volatile};

use crate::types::PhysAddr;

/// Unified serial console interface implemented by PL011, 8250/16550, and test consoles.
pub trait SerialConsole {
    /// Initializes hardware registers and baud rate.
    fn init(&mut self);
    /// Returns `true` if the TX FIFO can accept at least one byte.
    fn is_tx_ready(&self) -> bool;
    /// Returns `true` if the RX FIFO is empty.
    fn is_rx_empty(&self) -> bool;
    /// Blocks until ready and transmits a single byte.
    fn putc(&mut self, byte: u8);
    /// Non-blocking receive: returns `Some(byte)` if available, else `None`.
    fn try_getc(&mut self) -> Option<u8>;
    /// Enables RX interrupt generation.
    fn enable_rx_irq(&mut self);
    /// Disables RX interrupt generation.
    fn disable_rx_irq(&mut self);

    /// Writes a byte slice, translating `\n` to `\r\n` if `translate_crlf` is `true`.
    fn write_bytes(&mut self, bytes: &[u8], translate_crlf: bool) {
        for &b in bytes {
            if translate_crlf && b == b'\n' {
                self.putc(b'\r');
            }
            self.putc(b);
        }
    }
}

/// Adapts any [`SerialConsole`] into a [`core::fmt::Write`] sink with `\n` -> `\r\n` expansion.
pub struct ConsoleWriter<'a, C: SerialConsole + ?Sized>(pub &'a mut C);

impl<C: SerialConsole + ?Sized> fmt::Write for ConsoleWriter<'_, C> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write_bytes(s.as_bytes(), true);
        Ok(())
    }
}

// ============================================================================
// ARM PrimeCell PL011 UART
// ============================================================================

/// PL011 register offsets.
pub mod pl011_reg {
    /// Data Register (`UARTDR`).
    pub const DR: usize = 0x00;
    /// Flag Register (`UARTFR`).
    pub const FR: usize = 0x18;
    /// Integer Baud Rate Register (`UARTIBRD`).
    pub const IBRD: usize = 0x24;
    /// Fractional Baud Rate Register (`UARTFBRD`).
    pub const FBRD: usize = 0x28;
    /// Line Control Register (`UARTLCR_H`).
    pub const LCR_H: usize = 0x2C;
    /// Control Register (`UARTCR`).
    pub const CR: usize = 0x30;
    /// Interrupt FIFO Level Select.
    pub const IFLS: usize = 0x34;
    /// Interrupt Mask Set/Clear (`UARTIMSC`).
    pub const IMSC: usize = 0x38;
    /// Raw Interrupt Status.
    pub const RIS: usize = 0x3C;
    /// Masked Interrupt Status.
    pub const MIS: usize = 0x40;
    /// Interrupt Clear Register (`UARTICR`).
    pub const ICR: usize = 0x44;
    /// DMA Control (`UARTDMACR`).
    pub const DMACR: usize = 0x48;

    /// `FR`: Receive FIFO empty (`RXFE`).
    pub const FR_RXFE: u32 = 1 << 4;
    /// `FR`: Transmit FIFO full (`TXFF`).
    pub const FR_TXFF: u32 = 1 << 5;
    /// `FR`: Transmit FIFO empty (`TXFE`).
    pub const FR_TXFE: u32 = 1 << 7;
    /// `LCR_H`: Enable FIFOs (`FEN`).
    pub const LCRH_FEN: u32 = 1 << 4;
    /// `LCR_H`: 8-bit word length (`WLEN = 0b11`).
    pub const LCRH_WLEN_8: u32 = 0b11 << 5;
    /// `CR`: UART Enable (`UARTEN`), TX Enable (`TXE`), RX Enable (`RXE`).
    pub const CR_ENABLE_TX_RX: u32 = (1 << 0) | (1 << 8) | (1 << 9);
    /// `IMSC`: RX interrupt (`RXIM`) and RX timeout (`RTIM`).
    pub const IMSC_RX: u32 = (1 << 4) | (1 << 6);
}

/// Computes `(ibrd, fbrd)` PL011 baud-rate dividers for `clk_hz` and `baudrate`.
///
/// Carries `fbrd == 64` into `ibrd + 1` (since `UARTFBRD` is 6 bits, `0..=63`) and clamps
/// `UARTIBRD` to `[1, 0xFFFF]` because `UARTIBRD == 0` disables the PL011 baud generator.
pub const fn pl011_baud_dividers(clk_hz: u32, baudrate: u32) -> (u32, u32) {
    if baudrate == 0 || clk_hz == 0 {
        return (1, 0);
    }
    let denom = 16u64 * (baudrate as u64);
    let mut ibrd = (clk_hz as u64) / denom;
    let rem = (clk_hz as u64) % denom;
    let temp = (8 * rem) / (baudrate as u64);
    let mut fbrd = (temp >> 1) + (temp & 1);
    if fbrd >= 64 {
        ibrd += 1;
        fbrd = 0;
    }
    if ibrd == 0 {
        return (1, 0);
    }
    if ibrd >= 0xFFFF {
        return (0xFFFF, 0);
    }
    (ibrd as u32, fbrd as u32)
}

/// ARM PrimeCell PL011 UART MMIO driver (QEMU `virt` @ `0x0900_0000`, Phytium, etc.).
#[derive(Debug, Clone, Copy)]
pub struct Pl011Uart {
    base: PhysAddr,
    clk_hz: u32,
    baudrate: u32,
}

impl Pl011Uart {
    /// Creates a new [`Pl011Uart`] driver.
    ///
    /// # Safety
    /// `base` must be the mapped physical/virtual MMIO address of a PL011 peripheral before
    /// calling [`SerialConsole`] methods.
    pub const unsafe fn new(base: PhysAddr, clk_hz: u32, baudrate: u32) -> Self {
        Self {
            base,
            clk_hz,
            baudrate,
        }
    }

    #[inline]
    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: Constructor contract guarantees mapped PL011 MMIO region.
        unsafe { read_volatile((self.base.as_u64() as usize + offset) as *const u32) }
    }

    #[inline]
    fn write32(&self, offset: usize, val: u32) {
        // SAFETY: Constructor contract guarantees mapped PL011 MMIO region.
        unsafe { write_volatile((self.base.as_u64() as usize + offset) as *mut u32, val) }
    }
}

impl SerialConsole for Pl011Uart {
    fn init(&mut self) {
        self.write32(pl011_reg::CR, 0);
        self.write32(pl011_reg::ICR, 0x7FF);
        let (ibrd, fbrd) = pl011_baud_dividers(self.clk_hz, self.baudrate);
        self.write32(pl011_reg::IBRD, ibrd);
        self.write32(pl011_reg::FBRD, fbrd);
        self.write32(
            pl011_reg::LCR_H,
            pl011_reg::LCRH_WLEN_8 | pl011_reg::LCRH_FEN,
        );
        self.write32(pl011_reg::IMSC, 0);
        self.write32(pl011_reg::CR, pl011_reg::CR_ENABLE_TX_RX);
    }

    #[inline]
    fn is_tx_ready(&self) -> bool {
        (self.read32(pl011_reg::FR) & pl011_reg::FR_TXFF) == 0
    }

    #[inline]
    fn is_rx_empty(&self) -> bool {
        (self.read32(pl011_reg::FR) & pl011_reg::FR_RXFE) != 0
    }

    fn putc(&mut self, byte: u8) {
        while !self.is_tx_ready() {
            core::hint::spin_loop();
        }
        self.write32(pl011_reg::DR, byte as u32);
    }

    fn try_getc(&mut self) -> Option<u8> {
        if self.is_rx_empty() {
            None
        } else {
            Some((self.read32(pl011_reg::DR) & 0xFF) as u8)
        }
    }

    fn enable_rx_irq(&mut self) {
        let imsc = self.read32(pl011_reg::IMSC) | pl011_reg::IMSC_RX;
        self.write32(pl011_reg::IMSC, imsc);
    }

    fn disable_rx_irq(&mut self) {
        let imsc = self.read32(pl011_reg::IMSC) & !pl011_reg::IMSC_RX;
        self.write32(pl011_reg::IMSC, imsc);
    }
}

// ============================================================================
// 8250 / 16550 / DesignWare APB UART
// ============================================================================

/// 8250 / 16550 register indices (scaled by `1 << reg_shift`).
pub mod uart8250_reg {
    /// Receive Buffer Register (`RBR`, read) / Transmit Holding Register (`THR`, write) / Divisor Latch Low (`DLL`).
    pub const RBR_THR_DLL: usize = 0;
    /// Interrupt Enable Register (`IER`) / Divisor Latch High (`DLH`).
    pub const IER_DLH: usize = 1;
    /// Interrupt Identification Register (`IIR`, read) / FIFO Control Register (`FCR`, write).
    pub const IIR_FCR: usize = 2;
    /// Line Control Register (`LCR`).
    pub const LCR: usize = 3;
    /// Modem Control Register (`MCR`).
    pub const MCR: usize = 4;
    /// Line Status Register (`LSR`).
    pub const LSR: usize = 5;
    /// DesignWare UART Status Register (`USR`, offset index `0x7C >> 2 = 31`).
    pub const DW_USR: usize = 31;

    /// `IER`: Received Data Available (`ERBFI`).
    pub const IER_ERBFI: u32 = 1 << 0;
    /// `LCR`: 8-bit data word (`WLS = 0b11`).
    pub const LCR_8N1: u32 = 0b11;
    /// `LCR`: Divisor Latch Access Bit (`DLAB`).
    pub const LCR_DLAB: u32 = 1 << 7;
    /// `FCR`: Enable & reset TX/RX FIFOs.
    pub const FCR_FIFO_ENABLE_RESET: u32 = 0b111;
    /// `MCR`: DTR + RTS.
    pub const MCR_DTR_RTS: u32 = 0b11;
    /// `LSR`: Data Ready (`DR`).
    pub const LSR_DR: u32 = 1 << 0;
    /// `LSR`: Transmitter Holding Register Empty (`THRE`).
    pub const LSR_THRE: u32 = 1 << 5;
    /// `LSR`: Transmitter Empty (`TEMT`).
    pub const LSR_TEMT: u32 = 1 << 6;
}

/// Computes the 16-bit 8250 baud-rate divisor for `clk_hz` and `baudrate`.
pub const fn uart8250_baud_divisor(clk_hz: u32, baudrate: u32) -> u16 {
    if baudrate == 0 || clk_hz == 0 {
        return 1;
    }
    let denom = 16u64 * (baudrate as u64);
    let div = ((clk_hz as u64) + (denom / 2)) / denom;
    if div == 0 {
        1
    } else if div > u16::MAX as u64 {
        u16::MAX
    } else {
        div as u16
    }
}

/// Maximum supported 8250 `reg_shift` (`3` = 8-byte register stride).
pub const MAX_UART8250_REG_SHIFT: u8 = 3;

/// NS16550A / DesignWare APB 8250 UART MMIO driver (e.g., ATK-DLRK3588 @ `0xfeb5_0000`).
#[derive(Debug, Clone, Copy)]
pub struct Uart8250 {
    base: PhysAddr,
    clk_hz: u32,
    baudrate: u32,
    reg_shift: u8,
    io_width_32: bool,
}

impl Uart8250 {
    /// Creates a new [`Uart8250`] driver.
    ///
    /// - `reg_shift`: `2` for 32-bit aligned SoC registers (such as DW APB UART), `0` for byte-packed 8250.
    /// - `io_width_32`: `true` for 32-bit MMIO reads/writes, `false` for 8-bit MMIO reads/writes.
    ///
    /// # Safety
    /// `base` must be the mapped physical/virtual MMIO address of an 8250/16550 peripheral.
    pub const unsafe fn new(
        base: PhysAddr,
        clk_hz: u32,
        baudrate: u32,
        reg_shift: u8,
        io_width_32: bool,
    ) -> Self {
        Self {
            base,
            clk_hz,
            baudrate,
            reg_shift: if reg_shift > MAX_UART8250_REG_SHIFT {
                MAX_UART8250_REG_SHIFT
            } else {
                reg_shift
            },
            io_width_32,
        }
    }

    /// Computes the byte offset for register index `reg_idx` with clamped `reg_shift`.
    #[inline]
    pub const fn reg_offset(&self, reg_idx: usize) -> usize {
        reg_idx << (self.reg_shift as usize)
    }

    #[inline]
    fn reg_addr(&self, reg_idx: usize) -> usize {
        self.base.as_u64() as usize + self.reg_offset(reg_idx)
    }

    #[inline]
    fn read_reg(&self, reg_idx: usize) -> u32 {
        let addr = self.reg_addr(reg_idx);
        // SAFETY: Constructor contract guarantees valid mapped 8250 MMIO region.
        unsafe {
            if self.io_width_32 {
                read_volatile(addr as *const u32)
            } else {
                read_volatile(addr as *const u8) as u32
            }
        }
    }

    #[inline]
    fn write_reg(&self, reg_idx: usize, val: u32) {
        let addr = self.reg_addr(reg_idx);
        // SAFETY: Constructor contract guarantees valid mapped 8250 MMIO region.
        unsafe {
            if self.io_width_32 {
                write_volatile(addr as *mut u32, val);
            } else {
                write_volatile(addr as *mut u8, val as u8);
            }
        }
    }
}

impl SerialConsole for Uart8250 {
    fn init(&mut self) {
        self.write_reg(uart8250_reg::IER_DLH, 0);
        let div = uart8250_baud_divisor(self.clk_hz, self.baudrate);
        self.write_reg(
            uart8250_reg::LCR,
            uart8250_reg::LCR_DLAB | uart8250_reg::LCR_8N1,
        );
        self.write_reg(uart8250_reg::RBR_THR_DLL, (div & 0xFF) as u32);
        self.write_reg(uart8250_reg::IER_DLH, ((div >> 8) & 0xFF) as u32);
        self.write_reg(uart8250_reg::LCR, uart8250_reg::LCR_8N1);
        self.write_reg(uart8250_reg::IIR_FCR, uart8250_reg::FCR_FIFO_ENABLE_RESET);
        self.write_reg(uart8250_reg::MCR, uart8250_reg::MCR_DTR_RTS);
    }

    #[inline]
    fn is_tx_ready(&self) -> bool {
        (self.read_reg(uart8250_reg::LSR) & uart8250_reg::LSR_THRE) != 0
    }

    #[inline]
    fn is_rx_empty(&self) -> bool {
        (self.read_reg(uart8250_reg::LSR) & uart8250_reg::LSR_DR) == 0
    }

    fn putc(&mut self, byte: u8) {
        while !self.is_tx_ready() {
            core::hint::spin_loop();
        }
        self.write_reg(uart8250_reg::RBR_THR_DLL, byte as u32);
    }

    fn try_getc(&mut self) -> Option<u8> {
        if self.is_rx_empty() {
            None
        } else {
            Some((self.read_reg(uart8250_reg::RBR_THR_DLL) & 0xFF) as u8)
        }
    }

    fn enable_rx_irq(&mut self) {
        let ier = self.read_reg(uart8250_reg::IER_DLH) | uart8250_reg::IER_ERBFI;
        self.write_reg(uart8250_reg::IER_DLH, ier);
    }

    fn disable_rx_irq(&mut self) {
        let ier = self.read_reg(uart8250_reg::IER_DLH) & !uart8250_reg::IER_ERBFI;
        self.write_reg(uart8250_reg::IER_DLH, ier);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use alloc::vec::Vec;
    use core::fmt::Write;

    struct MockConsole {
        tx: Vec<u8>,
        rx: VecDeque<u8>,
        rx_irq_enabled: bool,
    }

    impl MockConsole {
        fn new() -> Self {
            Self {
                tx: Vec::new(),
                rx: VecDeque::new(),
                rx_irq_enabled: false,
            }
        }
    }

    impl SerialConsole for MockConsole {
        fn init(&mut self) {}
        fn is_tx_ready(&self) -> bool {
            true
        }
        fn is_rx_empty(&self) -> bool {
            self.rx.is_empty()
        }
        fn putc(&mut self, byte: u8) {
            self.tx.push(byte);
        }
        fn try_getc(&mut self) -> Option<u8> {
            self.rx.pop_front()
        }
        fn enable_rx_irq(&mut self) {
            self.rx_irq_enabled = true;
        }
        fn disable_rx_irq(&mut self) {
            self.rx_irq_enabled = false;
        }
    }

    #[test]
    fn baudrate_calculations() {
        // PL011: 24 MHz / (16 * 115200) = 13.0208 -> IBRD=13, FBRD=1
        assert_eq!(pl011_baud_dividers(24_000_000, 115_200), (13, 1));
        // Division-by-zero guards
        assert_eq!(pl011_baud_dividers(0, 115_200), (1, 0));
        assert_eq!(pl011_baud_dividers(24_000_000, 0), (1, 0));
        // FBRD rounding carry: 16 * 115200 * 14 - 1 = 25_804_799 -> FBRD=64 carries to (14, 0)
        assert_eq!(pl011_baud_dividers(25_804_799, 115_200), (14, 0));
        // IBRD underflow (< 1) clamps to (1, 0) and overflow (> 0xFFFF) clamps to (0xFFFF, 0)
        assert_eq!(pl011_baud_dividers(100_000, 115_200), (1, 0));
        assert_eq!(pl011_baud_dividers(u32::MAX, 1), (0xFFFF, 0));

        // ATK-DLRK3588 8250: 24 MHz / (16 * 1_500_000) = 1
        assert_eq!(uart8250_baud_divisor(24_000_000, 1_500_000), 1);
        assert_eq!(uart8250_baud_divisor(24_000_000, 115_200), 13);
        assert_eq!(uart8250_baud_divisor(24_000_000, 0), 1);
        assert_eq!(uart8250_baud_divisor(0, 115_200), 1);
        assert_eq!(uart8250_baud_divisor(u32::MAX, 1), u16::MAX);

        // Reg-shift clamping avoids shift overflow on invalid reg_shift >= 64
        // SAFETY: Only computing register offset without performing MMIO.
        let u =
            unsafe { Uart8250::new(PhysAddr::new(0xFE66_0000), 24_000_000, 115_200, 200, true) };
        assert_eq!(u.reg_offset(uart8250_reg::LSR), uart8250_reg::LSR << 3);
    }

    #[test]
    fn console_writer_crlf_and_rx() {
        let mut con = MockConsole::new();
        con.rx.push_back(b'A');
        assert_eq!(con.try_getc(), Some(b'A'));
        assert_eq!(con.try_getc(), None);

        writeln!(ConsoleWriter(&mut con), "Taichu OK").unwrap();
        assert_eq!(con.tx, b"Taichu OK\r\n");
    }
}

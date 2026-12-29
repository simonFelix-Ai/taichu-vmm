// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! IRQ-safe synchronization primitives for EL2 and host test environments.
//!
//! On `aarch64`, [`IrqSafeSpinLock`] saves `DAIF`, masks interrupts (`daifset #0xf`) before
//! acquiring the lock, waits on the exclusive monitor under contention, and
//! restores the prior `DAIF` state when the RAII guard is dropped.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// Saves `DAIF` and disables EL2 interrupts on `aarch64`.
#[inline(always)]
fn save_and_disable_irqs() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let daif: u64;
        // SAFETY: Reading DAIF and masking DAIF at EL2 is safe and reversible via `restore_irqs`.
        unsafe {
            core::arch::asm!(
                "mrs {0}, daif",
                "msr daifset, #0xf",
                out(reg) daif,
                options(nomem, nostack)
            );
        }
        daif
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Restores previously saved `DAIF` bits on `aarch64`.
#[inline(always)]
fn restore_irqs(saved_daif: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Restoring a DAIF value previously returned by `save_and_disable_irqs`.
        unsafe {
            core::arch::asm!("msr daif, {0}", in(reg) saved_daif, options(nomem, nostack));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = saved_daif;
    }
}

/// An IRQ-safe spinlock protecting `T` with RAII guard restoration of interrupt state.
pub struct IrqSafeSpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: Access to `T` is serialized by `locked` with IRQs masked on the local CPU.
unsafe impl<T: Send> Send for IrqSafeSpinLock<T> {}
// SAFETY: Access to `T` is serialized by `locked` with IRQs masked on the local CPU.
unsafe impl<T: Send> Sync for IrqSafeSpinLock<T> {}

impl<T> IrqSafeSpinLock<T> {
    /// Creates a new unlocked [`IrqSafeSpinLock`] wrapping `value`.
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(value),
        }
    }

    /// Saves interrupt state, masks IRQs, and spins until the lock is acquired.
    #[inline(always)]
    pub fn lock(&self) -> IrqSafeSpinLockGuard<'_, T> {
        let saved_daif = save_and_disable_irqs();
        if self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_contended();
        }
        IrqSafeSpinLockGuard {
            lock: self,
            saved_daif,
        }
    }

    #[cold]
    #[inline(never)]
    fn lock_contended(&self) {
        loop {
            #[cfg(target_arch = "aarch64")]
            // SAFETY: The pointer addresses an AtomicBool in coherent shared RAM. The
            // exclusive load arms the monitor before WFE, so a remote unlock store
            // signals the waiter even if it arrives just before WFE.
            unsafe {
                core::arch::asm!(
                    "2: ldxrb {value:w}, [{lock}]",
                    "cbz {value:w}, 3f",
                    "wfe",
                    "b 2b",
                    "3: clrex",
                    lock = in(reg) self.locked.as_ptr(),
                    value = out(reg) _,
                    options(nostack, readonly),
                );
            }
            #[cfg(not(target_arch = "aarch64"))]
            while self.locked.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    /// Attempts to acquire the lock without spinning, restoring IRQs if already held.
    #[inline(always)]
    pub fn try_lock(&self) -> Option<IrqSafeSpinLockGuard<'_, T>> {
        let saved_daif = save_and_disable_irqs();
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(IrqSafeSpinLockGuard {
                lock: self,
                saved_daif,
            })
        } else {
            restore_irqs(saved_daif);
            None
        }
    }

    /// Returns `true` if the lock is currently held.
    #[inline]
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    /// Provides mutable access when the caller has exclusive `&mut self`.
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Consumes the lock and returns the wrapped value.
    #[inline]
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

/// RAII guard for [`IrqSafeSpinLock`]. Releases the lock and restores `DAIF` on drop.
pub struct IrqSafeSpinLockGuard<'a, T> {
    lock: &'a IrqSafeSpinLock<T>,
    saved_daif: u64,
}

impl<T> Deref for IrqSafeSpinLockGuard<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `self` holds the spinlock exclusively.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for IrqSafeSpinLockGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `self` holds the spinlock exclusively.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for IrqSafeSpinLockGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        restore_irqs(self.saved_daif);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinlock_basic_and_try_lock() {
        let lock = IrqSafeSpinLock::new(42u32);
        {
            let mut g = lock.lock();
            assert!(lock.is_locked());
            assert!(lock.try_lock().is_none());
            *g = 99;
        }
        assert!(!lock.is_locked());
        let g2 = lock.try_lock().expect("lock should be free");
        assert_eq!(*g2, 99);
    }
}

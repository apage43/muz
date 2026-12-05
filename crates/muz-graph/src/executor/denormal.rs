//! Flush-to-zero and denormals-are-zero for threads that run DSP kernels.
//!
//! Recursive filters and feedback delays decay into subnormal floats, which
//! cost tens to hundreds of times more per operation than normal ones. Every
//! thread that runs kernels sets both flags so that subnormal results and
//! inputs are treated as zero. The flags are applied on worker threads and on
//! the calling thread alike, so a chain produces the same samples whichever
//! thread runs it.
//!
//! This is the only `unsafe` in the crate. Each block is a single instruction
//! that reads or writes the floating-point control register of the current
//! thread. Only the two flush bits are changed, which alters nothing but the
//! treatment of subnormal values: rounding mode and exception masks keep their
//! defaults. Compiler constant folding does not see the flags, so a subnormal
//! that the optimiser evaluates ahead of time may survive; that is harmless.

#[cfg(target_arch = "x86_64")]
mod arch {
    use core::arch::asm;

    /// MXCSR bit 15 (flush to zero) and bit 6 (denormals are zero).
    pub const FLUSH: u32 = 0x8040;
    pub type Control = u32;

    pub fn read() -> Control {
        let mut value: u32 = 0;
        // SAFETY: STMXCSR stores the 32-bit SSE control register to the given
        // address, which is a live, writable, properly aligned `u32`. SSE is
        // part of the x86_64 baseline.
        unsafe {
            asm!(
                "stmxcsr dword ptr [{}]",
                in(reg) &raw mut value,
                options(nostack, preserves_flags)
            );
        }
        value
    }

    pub fn write(value: Control) {
        // SAFETY: LDMXCSR loads the SSE control register from the given
        // address, which is a live, readable `u32`. The value is one this
        // thread read with STMXCSR, with at most the two flush bits changed,
        // so no reserved bit is set and no exception is unmasked.
        unsafe {
            asm!(
                "ldmxcsr dword ptr [{}]",
                in(reg) &raw const value,
                options(nostack, readonly, preserves_flags)
            );
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arch {
    use core::arch::asm;

    /// FPCR bit 24 (FZ): flush subnormal results and inputs to zero.
    pub const FLUSH: u64 = 1 << 24;
    pub type Control = u64;

    pub fn read() -> Control {
        let value: u64;
        // SAFETY: reading FPCR is unprivileged and has no side effects.
        unsafe {
            asm!("mrs {}, fpcr", out(reg) value, options(nomem, nostack, preserves_flags));
        }
        value
    }

    pub fn write(value: Control) {
        // SAFETY: writing FPCR is unprivileged. The value is one this thread
        // read from FPCR, with at most the FZ bit changed.
        unsafe {
            asm!("msr fpcr, {}", in(reg) value, options(nomem, nostack, preserves_flags));
        }
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod arch {
    pub const FLUSH: u8 = 0;
    pub type Control = u8;
    pub fn read() -> Control {
        0
    }
    pub fn write(_: Control) {}
}

/// Turns the flush flags on for the rest of the calling thread's life. For
/// threads the executor owns.
pub(crate) fn enable_for_thread() {
    arch::write(arch::read() | arch::FLUSH);
}

/// Whether both flush flags are on for the calling thread.
pub(crate) fn enabled() -> bool {
    arch::FLUSH != 0 && arch::read() & arch::FLUSH == arch::FLUSH
}

/// Turns the flush flags on for the calling thread until dropped, then
/// restores what the caller had. For chains processed on a borrowed thread,
/// such as a plugin host's audio thread.
pub struct DenormalGuard {
    saved: arch::Control,
}

impl DenormalGuard {
    #[must_use]
    pub fn new() -> Self {
        let saved = arch::read();
        if saved & arch::FLUSH != arch::FLUSH {
            arch::write(saved | arch::FLUSH);
        }
        Self { saved }
    }
}

impl Default for DenormalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DenormalGuard {
    fn drop(&mut self) {
        if self.saved & arch::FLUSH != arch::FLUSH {
            arch::write(self.saved);
        }
    }
}

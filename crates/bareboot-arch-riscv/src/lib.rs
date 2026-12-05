#![no_std]

//! RISC-V `ArchBoot` implementation for WCH QingKe (CH32) targets.
//!
//! Mirrors [`bareboot-arch-cortexm`] but for the RISC-V reset-vector / jump
//! contract used by the WCH QingKe cores:
//!
//! - The application vector table starts with a 32-bit stack pointer at
//!   `app_base`, followed by the reset entry address at `app_base + 4`.
//! - A valid reset PC is naturally aligned (the RISC-V `mtvec` mode bits live
//!   in the low two bits of the *trap* vector, not the reset entry, so the
//!   application entry address itself must be even and inside the app slot).
//! - Jumping to the application programs `mtvec`, issues `fence.i` to flush the
//!   instruction cache, then branches to the reset entry with `jr`.
//!
//! References upstream: `bareBoot/targets/ch32v203-usb/src/main.rs`
//! (`Flash::boot_jump`), `bareBoot/crates/bareboot-core/src/runner.rs`
//! (`RiscvArch` test mock).

use bareboot_core::ArchBoot;

/// RISC-V (WCH QingKe) `ArchBoot` implementation.
pub struct RiscvArch;

impl ArchBoot for RiscvArch {
    #[inline]
    fn is_valid_pc(pc: u32, app_base: u32, app_end: u32) -> bool {
        // RISC-V reset entry must be even (no Thumb bit) and within the app slot.
        pc != 0 && pc != 0xFFFF_FFFF && (pc & 1) == 0 && pc >= app_base && pc < app_end
    }

    unsafe fn jump_to_app(app_base: u32) -> ! {
        #[cfg(target_arch = "riscv32")]
        unsafe {
            // Mask all WCH QingKe PFIC interrupts before transferring control.
            // PFIC_ICER (0xE000_E020) is a write-1-to-clear enable register;
            // writing all-ones disables every interrupt source. This is the
            // RISC-V analogue of the Cortex-M NVIC_ICER clear in
            // bareboot-arch-cortexm. (PFIC reset key is datasheet-pending and
            // intentionally not used here; only the safe ICER clear is done.)
            const PFIC_ICER: *mut u32 = 0xE000_E020 as *mut u32;
            core::ptr::write_volatile(PFIC_ICER, 0xFFFF_FFFF);

            // Disable machine-mode interrupts and install the application trap
            // vector before flushing the instruction cache and branching.
            core::arch::asm!("csrrw x0, mstatus, x0");
            core::arch::asm!("csrw mtvec, {}", in(reg) app_base);
            core::arch::asm!("fence.i");
            let reset = core::ptr::read_volatile((app_base + 4) as *const u32);
            core::arch::asm!("jr {}", in(reg) reset);
            loop {
                core::hint::spin_loop();
            }
        }

        #[cfg(not(target_arch = "riscv32"))]
        unsafe {
            // Host / non-RISC-V build: no application to jump to.
            let _ = app_base;
            loop {
                core::hint::spin_loop();
            }
        }
    }

    fn system_reset() -> ! {
        #[cfg(target_arch = "riscv32")]
        unsafe {
            // WCH QingKe has no architectural software-reset register; park with
            // interrupts disabled. Callers that need a true reset use the
            // platform's own reset path.
            core::arch::asm!("csrrw x0, mstatus, x0");
            loop {
                core::hint::spin_loop();
            }
        }

        #[cfg(not(target_arch = "riscv32"))]
        loop {
            core::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_pc_and_bounds_check() {
        // RISC-V requires an even PC inside [app_base, app_end).
        assert!(RiscvArch::is_valid_pc(0x0800_1000, 0x0800_1000, 0x0801_0000));
        assert!(RiscvArch::is_valid_pc(0x0800_1002, 0x0800_1000, 0x0801_0000));
        // Odd PC is rejected (that is the ARM Thumb convention, not RISC-V).
        assert!(!RiscvArch::is_valid_pc(0x0800_1001, 0x0800_1000, 0x0801_0000));
        // Out of bounds.
        assert!(!RiscvArch::is_valid_pc(0x0800_0FFF, 0x0800_1000, 0x0801_0000));
        assert!(!RiscvArch::is_valid_pc(0x0801_0000, 0x0800_1000, 0x0801_0000));
        // Blank / zero.
        assert!(!RiscvArch::is_valid_pc(0, 0x0800_1000, 0x0801_0000));
        assert!(!RiscvArch::is_valid_pc(0xFFFF_FFFF, 0x0800_1000, 0x0801_0000));
    }
}
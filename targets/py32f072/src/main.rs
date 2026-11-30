#![no_std]
#![no_main]

use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{check_and_clear_bootloader_request, ArchBoot, FlashTarget};
use bareboot_py32f072::{Py32FlashTarget, APP_BASE, APP_END, MAILBOX_ADDR};
use cortex_m_rt::entry;
use panic_halt as _;

#[entry]
fn main() -> ! {
    let stay_in_bootloader = check_and_clear_bootloader_request(MAILBOX_ADDR);
    if !stay_in_bootloader {
        let pc = unsafe { core::ptr::read_volatile((APP_BASE + 4) as *const u32) };
        if CortexMArch::is_valid_pc(pc, APP_BASE, APP_END) {
            unsafe {
                Py32FlashTarget::boot_jump(APP_BASE);
            }
        }
    }

    // Recovery idle loop (UART / I2C Katapult framing hooks attach here)
    loop {
        cortex_m::asm::wfi();
    }
}

#![no_std]
#![no_main]

//! Thin BareBoot STM32G4 binary entry point.
//!
//! All platform logic (clocks, flash, FDCAN transport, `BootPlatform` impl)
//! lives in the `bareboot_stm32g4` library crate; this binary only installs
//! the cortex-m-rt entry and delegates to [`bareboot_stm32g4::run`].

use cortex_m_rt::entry;

#[entry]
fn main() -> ! {
    bareboot_stm32g4::run()
}

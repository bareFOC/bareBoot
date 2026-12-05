#![no_std]
#![no_main]

//! Thin BareBoot STM32H503 binary entry point.
//!
//! All platform logic (clocks, flash, transports, `BootPlatform` impl) lives in
//! the `bareboot-stm32h503-i3c` library crate; this binary only installs the
//! cortex-m-rt entry and delegates to [`bareboot_stm32h503_i3c::run`].

use cortex_m_rt::entry;

#[entry]
fn main() -> ! {
    bareboot_stm32h503_i3c::run()
}
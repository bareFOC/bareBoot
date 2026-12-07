#![no_std]
#![no_main]

//! Thin nRF52840-UART BareBoot binary entry point.
//!
//! All platform logic lives in the `bareboot_nrf52840_uart` library crate
//! ([`bareboot_nrf52840_uart::platform::run`]); this binary only installs the
//! cortex-m-rt entry and delegates.

use cortex_m_rt::entry;
use panic_halt as _;

#[entry]
fn main() -> ! {
    bareboot_nrf52840_uart::platform::run()
}

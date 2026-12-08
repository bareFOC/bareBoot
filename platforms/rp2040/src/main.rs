#![no_std]
#![no_main]

//! RP2040 BareBoot target: USB CDC Katapult recovery from flash 0x10000000
//! (or UART Multibus under feature `uart-multibus`).
//!
//! Thin binary entry: all platform logic lives in the `bareboot_rp2040`
//! library crate (`platform::run`, `BootPlatform` + `BootRunner`); this
//! binary only installs the executor entry and delegates. The RP2040
//! second-stage bootloader (`boot2`, 256 B at flash origin) is emitted by
//! embassy-rp and placed by the `.boot2` section in `memory.x`.

use embassy_executor::Spawner;
use panic_halt as _;

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    bareboot_rp2040::platform::run()
}

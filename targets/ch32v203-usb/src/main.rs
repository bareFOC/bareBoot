#![no_std]
#![no_main]

//! CH32V203 BareBoot target: USB CDC recovery (RISC-V/QingKe).
//!
//! Thin binary entry: all platform logic lives in the
//! `bareboot_ch32v203_usb` library crate (`platform::run`,
//! `BootPlatform` + `BootRunner` + `RiscvArch`); this binary only
//! installs the qingke-rt executor entry and delegates.

use embassy_executor::Spawner;
use panic_halt as _;

#[embassy_executor::main(entry = "qingke_rt::entry")]
async fn main(_spawner: Spawner) {
    bareboot_ch32v203_usb::platform::run()
}

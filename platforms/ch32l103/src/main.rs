#![no_std]
#![no_main]

//! CH32L103 BareBoot target: UART Multibus / single-wire half-duplex
//! recovery (QingKe V4C, RV32IMAC).
//!
//! Thin binary entry: all platform logic lives in the
//! `bareboot_ch32l103` library crate (`platform::run`,
//! `BootPlatform` + `BootRunner` + `RiscvArch`).

use embassy_executor::Spawner;
use panic_halt as _;

#[embassy_executor::main(entry = "qingke_rt::entry")]
async fn main(_spawner: Spawner) {
    bareboot_ch32l103::platform::run()
}

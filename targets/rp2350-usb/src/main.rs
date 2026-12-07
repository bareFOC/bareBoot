#![no_std]
#![no_main]

//! RP2350 BareBoot target: USB CDC Katapult recovery from flash 0x10000000.
//!
//! Thin binary entry: all platform logic lives in the `bareboot_rp2350`
//! library crate (`platform::run`, `BootPlatform` + `BootRunner`); this
//! binary installs the executor entry, delegates, and carries the RP2350
//! bootrom image-definition block below (it must stay in the binary's
//! vector-table section so the bootrom block-loop scanner finds it within
//! the first 4 KB of flash).

use embassy_executor::Spawner;
use panic_halt as _;

/// RP2350 bootrom image definition.
///
/// The RP2350 bootrom will not execute a raw XIP image from flash unless the
/// first 256 bytes contain this signature sequence. Without it the bootrom
/// falls back to USB boot (BOOTSEL), which production units do not have.
/// Mirrors ref/katapult/src/rp2040/rpxxxx_link.lds.S.
///
/// Placed in the vector table's interrupt section so the linker extends the
/// vector table with it (within the first 4 KB of flash), where the RP2350
/// bootrom block-loop scanner finds it. Keeps `_stext` auto-adjusted by
/// cortex-m-rt, so no manual linker-script address math is needed.
#[used]
#[link_section = ".vector_table.interrupts"]
static IMAGE_DEFINITION: [u32; 5] = [
    0xffff_ded3,
    0x1021_0142,
    0x0000_01ff,
    0x0000_0000,
    0xab12_3579,
];

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    bareboot_rp2350::platform::run()
}

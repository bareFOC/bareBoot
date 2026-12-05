#![no_std]
#![no_main]

//! Thin PY32F072 BareBoot binary entry point.
//!
//! All platform logic lives in the `bareboot_py32f072` library crate
//! ([`bareboot_py32f072::platform::run`]); this binary only installs the
//! cortex-m-rt entry and delegates.

use cortex_m_rt::entry;
use panic_halt as _;

#[entry]
fn main() -> ! {
    bareboot_py32f072::platform::run()
}
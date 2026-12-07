//! RP2040 UART Multibus profile (uart-multibus-transport task 3.3).
//!
//! Integration note (bareboot-platform-unification): the HAL below is
//! verbatim from the uart-multibus lane; the former private
//! `dispatch_one` loop was replaced by `BootRunner` over this transport
//! (`run_platform`), unifying commit journaling, boot window and jump
//! semantics with the USB path.
//!
//! UART0 PL011 with GP0 = UP (TX) and GP1 = DOWN (RX). PL011 has no
//! open-drain mux, so discovery open-drain is obtained from
//! `PADS_BANK0` GPIO0.OD (pad becomes wired-AND: TX high releases the
//! pad to the host pull-up, TX low pulls it down); `RxIdle` disconnects
//! GP0 entirely (funcsel SIO, floating input) instead of letting the
//! PL011 idle-drive the shared UP wire. A PIO open-drain TX variant is
//! the bench-phase alternative if PADS.OD proves insufficient
//! (assessment section 2.3). Boot tier 115200 from the 125 MHz
//! `clk_peri` the existing embassy-rp config produces. Bench
//! verification deferred with hardware testing.

use bareboot_framing::{BusDriveMode, UartMultibusHal};

const UART0_BASE: u32 = 0x4003_4000;
const DR: *mut u32 = UART0_BASE as *mut u32;
const FR: *const u32 = (UART0_BASE + 0x18) as *const u32;
const IBRD: *mut u32 = (UART0_BASE + 0x24) as *mut u32;
const FBRD: *mut u32 = (UART0_BASE + 0x28) as *mut u32;
const LCRH: *mut u32 = (UART0_BASE + 0x2C) as *mut u32;
const CR: *mut u32 = (UART0_BASE + 0x30) as *mut u32;
const IO_BANK0_BASE: u32 = 0x4001_4000;
const PADS_BANK0_BASE: u32 = 0x4001_C000;
/// embassy-rp default `clk_peri` (125 MHz); bench-verify against the
/// actual clock tree if the app config changes it.
const UART_CLK_HZ: u32 = 125_000_000;
const FUNCSEL_SIO: u32 = 0;
const FUNCSEL_UART: u32 = 2;

fn baud_divisors(baud: u32) -> (u32, u32) {
    let baud = baud.max(1200);
    let denom = 16 * baud;
    let mut ibrd = UART_CLK_HZ / denom;
    let rem = UART_CLK_HZ % denom;
    let mut fbrd = (rem * 64 + denom / 2) / denom;
    if fbrd == 64 {
        fbrd = 0;
        ibrd += 1;
    }
    (ibrd.max(1), fbrd)
}

fn set_up_mode(mode: BusDriveMode) {
    let gpio0_ctrl = (IO_BANK0_BASE + 0x04) as *mut u32;
    let pads0 = (PADS_BANK0_BASE + 0x04) as *mut u32;
    // SAFETY: IO_BANK0/PADS_BANK0 registers are mapped; only GP0's
    // funcsel field and pad-control bits are touched. RxIdle selects the
    // SIO function (input by default) so GP0 floats; TX modes select the
    // UART function with PADS.OD giving true open-drain when requested.
    unsafe {
        let pads = core::ptr::read_volatile(pads0);
        match mode {
            BusDriveMode::RxIdle => {
                core::ptr::write_volatile(
                    gpio0_ctrl,
                    (core::ptr::read_volatile(gpio0_ctrl) & !0x1F) | FUNCSEL_SIO,
                );
                // IE on (input enabled), OD off: floating input, no pull.
                core::ptr::write_volatile(pads0, (pads | (1 << 6)) & !(1 << 7));
            }
            BusDriveMode::TxOpenDrain => {
                core::ptr::write_volatile(
                    gpio0_ctrl,
                    (core::ptr::read_volatile(gpio0_ctrl) & !0x1F) | FUNCSEL_UART,
                );
                core::ptr::write_volatile(pads0, pads | (1 << 6) | (1 << 7));
            }
            BusDriveMode::TxPushPull => {
                core::ptr::write_volatile(
                    gpio0_ctrl,
                    (core::ptr::read_volatile(gpio0_ctrl) & !0x1F) | FUNCSEL_UART,
                );
                core::ptr::write_volatile(pads0, (pads | (1 << 6)) & !(1 << 7));
            }
        }
    }
}

pub struct RpMultibusHal {
    #[allow(dead_code)]
    baud: u32,
}

impl RpMultibusHal {
    pub fn new() -> Self {
        // SAFETY: UART0/IO_BANK0/PADS registers are mapped; the PL011 is
        // programmed with FIFOs disabled (FEN=0, byte polling), 8N1.
        unsafe {
            core::ptr::write_volatile(CR, 0);
            core::ptr::write_volatile(LCRH, 0);
            let (ibrd, fbrd) = baud_divisors(bareboot_protocol::multibus::BOOT_BAUD);
            core::ptr::write_volatile(IBRD, ibrd);
            core::ptr::write_volatile(FBRD, fbrd);
            core::ptr::write_volatile(LCRH, 0x60); // WLEN=11 (8-bit)
            core::ptr::write_volatile(CR, 0x301); // UARTEN | TXE | RXE

            // GP1 (DOWN/RX): UART function, input enabled.
            let gpio1_ctrl = (IO_BANK0_BASE + 0x0C) as *mut u32;
            core::ptr::write_volatile(
                gpio1_ctrl,
                (core::ptr::read_volatile(gpio1_ctrl) & !0x1F) | FUNCSEL_UART,
            );
            let pads1 = (PADS_BANK0_BASE + 0x08) as *mut u32;
            core::ptr::write_volatile(pads1, core::ptr::read_volatile(pads1) | (1 << 6));
        }
        set_up_mode(BusDriveMode::RxIdle);
        Self { baud: bareboot_protocol::multibus::BOOT_BAUD }
    }
}

impl UartMultibusHal for RpMultibusHal {
    fn set_tx_mode(&mut self, mode: BusDriveMode) {
        set_up_mode(mode);
    }

    fn set_baud(&mut self, baud: u32) {
        self.baud = baud;
        // SAFETY: PL011 divisor update sequence — disable UART, write
        // divisors, rewrite LCRH to latch, re-enable.
        unsafe {
            core::ptr::write_volatile(CR, 0);
            let (ibrd, fbrd) = baud_divisors(baud);
            core::ptr::write_volatile(IBRD, ibrd);
            core::ptr::write_volatile(FBRD, fbrd);
            let lcrh = core::ptr::read_volatile(LCRH);
            core::ptr::write_volatile(LCRH, lcrh);
            core::ptr::write_volatile(CR, 0x301);
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        // SAFETY: FR/DR are mapped; DR read only when RXFE is clear.
        // (PL011 error flags ride in DR[11:8] and clear on read; the
        // envelope CRC rejects any resulting corruption.)
        unsafe {
            if core::ptr::read_volatile(FR) & (1 << 4) == 0 {
                Some((core::ptr::read_volatile(DR) & 0xFF) as u8)
            } else {
                None
            }
        }
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: DR written only when TXFF is clear.
        unsafe {
            let mut spins = 0u32;
            while (core::ptr::read_volatile(FR) & (1 << 5)) != 0 && spins < 200_000 {
                spins += 1;
            }
            core::ptr::write_volatile(DR, byte as u32);
        }
    }

    fn wait_tx_complete(&mut self) {
        // Poll BUSY until the shift register drains, then tri-state via
        // the caller's set_tx_mode(RxIdle).
        let mut spins = 0u32;
        while unsafe { (core::ptr::read_volatile(FR) & (1 << 3)) != 0 } && spins < 500_000 {
            spins += 1;
        }
    }

    fn clear_rx_errors(&mut self) {
        // Drain any error-flagged bytes (flags clear on DR read).
        // SAFETY: DR reads bounded by RXFE each iteration.
        unsafe {
            let mut guard = 0u32;
            while (core::ptr::read_volatile(FR) & (1 << 4)) == 0 && guard < 64 {
                let _ = core::ptr::read_volatile(DR);
                guard += 1;
            }
        }
    }
}
/// Build the multibus `BootPlatform` and run the unified state machine
/// (begins after hal init + safe pins + flash/UID setup in
/// `platform::run`).
pub fn run_platform(
    shared: *mut crate::platform::SharedFlash,
    watchdog: crate::platform::RpWatchdogFeed,
    timer: crate::platform::RpTickTimer,
    uid: [u8; 12],
    mailbox: Option<usize>,
) -> ! {
    use bareboot_framing::{MultibusNodeState, UartMultibusTransport};
    let transport = UartMultibusTransport::new(
        RpMultibusHal::new(),
        0x40,
        bareboot_protocol::multibus::node_uid_from_uid(&uid),
        MultibusNodeState::Bootloader,
    );
    let platform = crate::platform::RpPlatform {
        app: crate::platform::RpFlashRegion::new(shared, crate::boot::APP_BASE, crate::boot::APP_END),
        commit: crate::platform::RpFlashRegion::new(
            shared,
            crate::boot::COMMIT_STATE_XIP,
            crate::boot::COMMIT_STATE_XIP + crate::platform::COMMIT_SECTOR as u32,
        ),
        transport,
        watchdog,
        timer,
        uid,
        legacy_cookie: mailbox,
        software_version: b"uart-multibus-0.1",
    };
    let mut runner = bareboot_core::BootRunner::<
        crate::platform::RpPlatform<UartMultibusTransport<RpMultibusHal>>,
        { crate::platform::PAGE },
        { crate::platform::COMMIT_SECTOR },
        { crate::platform::COMMIT_SLOT_ALIGN },
    >::new(platform);
    runner.run()
}

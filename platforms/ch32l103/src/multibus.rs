//! CH32L103 UART Multibus / single-wire half-duplex profile.
//!
//! USART1 (`PA9` = UP/TX, `PA10` = DOWN/RX) with mandatory CH32 GPIO
//! nibble reconfiguration (`RxIdle` = floating input `0x4`, `TxOpenDrain`
//! = AF open-drain `0x9`, `TxPushPull` = AF push-pull `0xB`).
//!
//! `PCLK2 = 48_000_000` Hz matches `ch32_hal::rcc::Config::SYSCLK_FREQ_96MHZ_HSI`
//! (`apb2_pre = DIV2` in `bareBoot/ref/ch32-hal/src/rcc/v1.rs`).
//!
//! When `uart-single-wire` is enabled, `UartMultibusTransport` runs with
//! `echo_suppress = true`, invoking [`Ch32l103MultibusHal::set_rx_enabled`]
//! (`CR1.RE`) and [`Ch32l103MultibusHal::flush_rx`] (drain `DR` while `RXNE`)
//! around TX turnaround.

use bareboot_framing::{BusDriveMode, UartMultibusHal};

const USART1_BASE: u32 = 0x4001_3800;
const SR: *const u32 = USART1_BASE as *const u32;
const DR: *mut u32 = (USART1_BASE + 0x04) as *mut u32;
const BRR: *mut u32 = (USART1_BASE + 0x08) as *mut u32;
const CR1: *mut u32 = (USART1_BASE + 0x0C) as *mut u32;
const GPIOA_BASE: u32 = 0x4001_0800;
const RCC_BASE: u32 = 0x4002_1000;
const PCLK2_HZ: u32 = 48_000_000;

const SR_RXNE: u32 = 1 << 5;
const SR_TC: u32 = 1 << 6;
const SR_TXE: u32 = 1 << 7;
const CR1_RE: u32 = 1 << 2;
const CR1_TE: u32 = 1 << 3;
const CR1_UE: u32 = 1 << 13;

// Resolved optional RS-485 DE pin: `Some((port, pin, active_low))`.
include!(concat!(env!("OUT_DIR"), "/de_pin_generated.rs"));

fn gpio_base(port: char) -> u32 {
    match port {
        'A' => 0x4001_0800,
        'B' => 0x4001_0C00,
        'C' => 0x4001_1000,
        'D' => 0x4001_1400,
        _ => 0x4001_0800,
    }
}

fn gpio_clock_bit(port: char) -> u32 {
    match port {
        'A' => 2,
        'B' => 3,
        'C' => 4,
        'D' => 5,
        _ => 2,
    }
}

/// Configure the optional RS-485 `DE` GPIO as push-pull output in idle state.
fn de_init() {
    let Some((port, pin, _active_low)) = DE_PIN_CONFIG else {
        return;
    };
    let base = gpio_base(port);
    // SAFETY: RCC APB2PCENR clock-gates the DE port; only that port's one
    // CRL/CRH nibble is rewritten.
    unsafe {
        let apb2pcenr = (RCC_BASE + 0x18) as *mut u32;
        core::ptr::write_volatile(
            apb2pcenr,
            core::ptr::read_volatile(apb2pcenr) | (1 << gpio_clock_bit(port)),
        );
        let cr = (base + if pin < 8 { 0 } else { 4 }) as *mut u32;
        let shift = (pin as u32 % 8) * 4;
        core::ptr::write_volatile(
            cr,
            (core::ptr::read_volatile(cr) & !(0xFu32 << shift)) | (0x3u32 << shift),
        );
    }
    de_write(false);
}

/// Drive optional RS-485 `DE` pin.
fn de_write(enable: bool) {
    let Some((port, pin, active_low)) = DE_PIN_CONFIG else {
        return;
    };
    let level = enable ^ active_low;
    let odr = (gpio_base(port) + 0x0C) as *mut u32;
    // SAFETY: DE port was initialized in `de_init`; only this ODR bit changes.
    unsafe {
        let cur = core::ptr::read_volatile(odr);
        if level {
            core::ptr::write_volatile(odr, cur | (1 << pin));
        } else {
            core::ptr::write_volatile(odr, cur & !(1 << pin));
        }
    }
}

fn set_up_mode(mode: BusDriveMode) {
    let crh = (GPIOA_BASE + 0x04) as *mut u32;
    let nibble: u32 = match mode {
        BusDriveMode::RxIdle => 0x4,
        BusDriveMode::TxOpenDrain => 0x9,
        BusDriveMode::TxPushPull => 0xB,
    };
    // SAFETY: GPIOA is clock-enabled in `new`; only PA9's CRH nibble changes.
    unsafe {
        core::ptr::write_volatile(
            crh,
            (core::ptr::read_volatile(crh) & !(0xFu32 << 4)) | (nibble << 4),
        );
    }
}

pub struct Ch32l103MultibusHal {
    #[allow(dead_code)]
    baud: u32,
}

impl Ch32l103MultibusHal {
    pub fn new() -> Self {
        // SAFETY: RCC APB2PCENR enables GPIOA (bit 2) + USART1 (bit 14);
        // PA10 gets AF input/floating or AF push-pull RX nibble, PA9 starts
        // floating input (`RxIdle`).
        unsafe {
            let apb2pcenr = (RCC_BASE + 0x18) as *mut u32;
            core::ptr::write_volatile(
                apb2pcenr,
                core::ptr::read_volatile(apb2pcenr) | (1 << 2) | (1 << 14),
            );
            let crh = (GPIOA_BASE + 0x04) as *mut u32;
            // PA10 (bits [11:8]): floating input (0x4) for USART1_RX.
            core::ptr::write_volatile(
                crh,
                (core::ptr::read_volatile(crh) & !(0xFu32 << 8)) | (0x4u32 << 8),
            );
            core::ptr::write_volatile(CR1, 0);
            let brr = (PCLK2_HZ + bareboot_protocol::multibus::BOOT_BAUD / 2)
                / bareboot_protocol::multibus::BOOT_BAUD;
            core::ptr::write_volatile(BRR, brr);
            core::ptr::write_volatile(CR1, CR1_UE | CR1_TE | CR1_RE);
        }
        set_up_mode(BusDriveMode::RxIdle);
        de_init();
        Self {
            baud: bareboot_protocol::multibus::BOOT_BAUD,
        }
    }

    fn clear_errors(&self) {
        // CH32 (STM32F1-style) error clear sequence: read SR, then DR.
        // SAFETY: mapped USART1 registers.
        unsafe {
            let _sr = core::ptr::read_volatile(SR);
            let _dr = core::ptr::read_volatile(DR);
        }
    }
}

impl UartMultibusHal for Ch32l103MultibusHal {
    fn set_tx_mode(&mut self, mode: BusDriveMode) {
        set_up_mode(mode);
    }

    fn set_baud(&mut self, baud: u32) {
        self.baud = baud;
        // SAFETY: BRR written while UE is cleared.
        unsafe {
            let cr1 = core::ptr::read_volatile(CR1);
            core::ptr::write_volatile(CR1, cr1 & !CR1_UE);
            let brr = (PCLK2_HZ + baud.max(1200) / 2) / baud.max(1200);
            core::ptr::write_volatile(BRR, brr);
            core::ptr::write_volatile(CR1, cr1 | CR1_UE);
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        // SAFETY: SR/DR are mapped; DR read only when RXNE is set.
        unsafe {
            let sr = core::ptr::read_volatile(SR);
            if sr & 0x0F != 0 {
                self.clear_errors();
                return None;
            }
            if sr & SR_RXNE != 0 {
                Some((core::ptr::read_volatile(DR) & 0xFF) as u8)
            } else {
                None
            }
        }
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: DR written after TXE sets (bounded spin).
        unsafe {
            let mut spins = 0u32;
            while (core::ptr::read_volatile(SR) & SR_TXE) == 0 && spins < 200_000 {
                spins += 1;
            }
            core::ptr::write_volatile(DR, byte as u32);
        }
    }

    fn wait_tx_complete(&mut self) {
        let mut spins = 0u32;
        while unsafe { (core::ptr::read_volatile(SR) & SR_TC) == 0 } && spins < 500_000 {
            spins += 1;
        }
    }

    fn set_tx_enable(&mut self, enable: bool) {
        de_write(enable);
    }

    fn flush_tc(&mut self) {
        self.wait_tx_complete();
    }

    fn clear_rx_errors(&mut self) {
        self.clear_errors();
    }

    fn set_rx_enabled(&mut self, enable: bool) {
        // SAFETY: only toggles CR1.RE (bit 2) on mapped USART1.
        unsafe {
            let cr1 = core::ptr::read_volatile(CR1);
            if enable {
                core::ptr::write_volatile(CR1, cr1 | CR1_RE);
            } else {
                core::ptr::write_volatile(CR1, cr1 & !CR1_RE);
            }
        }
    }

    fn flush_rx(&mut self) {
        // Drain stale RX bytes (e.g. single-wire echo) with a bounded loop.
        // SAFETY: mapped USART1 SR/DR registers.
        unsafe {
            for _ in 0..16 {
                if (core::ptr::read_volatile(SR) & SR_RXNE) == 0 {
                    break;
                }
                let _ = core::ptr::read_volatile(DR);
            }
        }
    }
}

/// Build the multibus `BootPlatform` and run the unified state machine.
pub fn run_platform(uid: [u8; 12]) -> ! {
    use bareboot_framing::{MultibusNodeState, UartMultibusTransport};
    let transport = UartMultibusTransport::new(
        Ch32l103MultibusHal::new(),
        0x40,
        bareboot_protocol::multibus::node_uid_from_uid(&uid),
        MultibusNodeState::Bootloader,
    )
    .with_echo_suppress(cfg!(feature = "uart-single-wire"));

    let platform = crate::platform::Ch32l103Platform {
        transport,
        uid,
        software_version: if cfg!(feature = "uart-single-wire") {
            b"uart-sw-0.1"
        } else {
            b"uart-multibus-0.1"
        },
    };
    let mut runner = bareboot_core::BootRunner::<
        crate::platform::Ch32l103Platform<UartMultibusTransport<Ch32l103MultibusHal>>,
        { crate::FLASH_PAGE_SIZE },
        { crate::COMMIT_SIZE as usize },
        16,
    >::new(platform);
    runner.run()
}

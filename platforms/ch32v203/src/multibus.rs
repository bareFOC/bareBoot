//! CH32V203 UART Multibus profile (uart-multibus-transport task 3.3).
//!
//! Integration note (bareboot-platform-unification): the HAL below is
//! verbatim from the uart-multibus lane; the former private
//! `dispatch_one` loop was replaced by `BootRunner` over this transport
//! (`run_platform`), so commit journaling/boot-window/jump semantics are
//! exactly the unified core ones.
//!
//! USART1 (PA9 = UP/TX, PA10 = DOWN/RX) with the mandatory CH32 GPIO
//! nibble reconfiguration: idle push-pull would fight the shared UP wire,
//! so `RxIdle` rewrites the PA9 CRH nibble to floating input, `TxOpenDrain`
//! to AF open-drain and `TxPushPull` to AF push-pull. Boot tier is 115200
//! (PCLK2 = 144 MHz from the existing `hal::init` config). Bench
//! verification is deferred with hardware testing.
//!
//! References: `reports/uart_multibus_transport_assessment.md` sections
//! 2.3/3.3, CH32V203 USART/GPIO register layout (STM32F1-style).

use bareboot_framing::{BusDriveMode, UartMultibusHal};

const USART1_BASE: u32 = 0x4001_3800;
const SR: *const u32 = USART1_BASE as *const u32;
const DR: *mut u32 = (USART1_BASE + 0x04) as *mut u32;
const BRR: *mut u32 = (USART1_BASE + 0x08) as *mut u32;
const CR1: *mut u32 = (USART1_BASE + 0x0C) as *mut u32;
const GPIOA_BASE: u32 = 0x4001_0800;
const RCC_BASE: u32 = 0x4002_1000;
const PCLK2_HZ: u32 = 144_000_000;

// Resolved optional RS-485 DE pin: `Some((port, pin, active_low))`.
include!(concat!(env!("OUT_DIR"), "/de_pin_generated.rs"));

fn gpio_base(port: char) -> u32 {
    match port {
        'A' => 0x4001_0800,
        'B' => 0x4001_0C00,
        'C' => 0x4001_1000,
        'D' => 0x4001_1400,
        'E' => 0x4001_1800,
        _ => 0x4001_0800,
    }
}

fn gpio_clock_bit(port: char) -> u32 {
    match port {
        'A' => 2,
        'B' => 3,
        'C' => 4,
        'D' => 5,
        'E' => 6,
        _ => 2,
    }
}

/// Configure the RS-485 `DE` GPIO as push-pull output and leave it in the
/// idle (receive) state. No-op when `BAREBOOT_DE_PIN` is unset.
fn de_init() {
    let Some((port, pin, _active_low)) = DE_PIN_CONFIG else {
        return;
    };
    let base = gpio_base(port);
    // SAFETY: RCC APB2ENR clock-gates the DE port; only that port's one
    // CRL/CRH nibble is rewritten. The pin is then driven to its idle level.
    unsafe {
        let apb2pcenr = (RCC_BASE + 0x18) as *mut u32;
        core::ptr::write_volatile(
            apb2pcenr,
            core::ptr::read_volatile(apb2pcenr) | (1 << gpio_clock_bit(port)),
        );
        let cr = (base + if pin < 8 { 0 } else { 4 }) as *mut u32;
        let shift = (pin as u32 % 8) * 4;
        // 0x3 = output push-pull, 50 MHz (CH32/STM32F1-style nibble).
        core::ptr::write_volatile(
            cr,
            (core::ptr::read_volatile(cr) & !(0xFu32 << shift)) | (0x3u32 << shift),
        );
    }
    de_write(false);
}

/// Drive `DE` to the transmit-enable level (`enable = true`) or back to the
/// idle receive level. Honors the `!` active-low modifier.
fn de_write(enable: bool) {
    let Some((port, pin, active_low)) = DE_PIN_CONFIG else {
        return;
    };
    let level = enable ^ active_low;
    let odr = (gpio_base(port) + 0x0C) as *mut u32;
    // SAFETY: the DE port clock and output nibble were configured in
    // `de_init`; only this single ODR bit is updated.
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
    // PA9 nibble in GPIOA_CRH (offset 0x04), bits [7:4]:
    //   0x4 = floating input (RxIdle), 0x9 = AF open-drain,
    //   0xB = AF push-pull. This nibble rewrite is mandatory on CH32:
    //   an idle push-pull TX would fight the shared UP bus.
    let crh = (GPIOA_BASE + 0x04) as *mut u32;
    let nibble: u32 = match mode {
        BusDriveMode::RxIdle => 0x4,
        BusDriveMode::TxOpenDrain => 0x9,
        BusDriveMode::TxPushPull => 0xB,
    };
    // SAFETY: GPIOA is clock-enabled in `new`; only PA9's CRH nibble is
    // touched, atomically per the read-modify-write of this one field.
    unsafe {
        core::ptr::write_volatile(crh, (core::ptr::read_volatile(crh) & !(0xFu32 << 4)) | (nibble << 4));
    }
}

pub struct Ch32MultibusHal {
    #[allow(dead_code)]
    baud: u32,
}

impl Ch32MultibusHal {
    pub fn new() -> Self {
        // SAFETY: RCC APB2ENR enables GPIOA (bit2) + USART1 (bit14);
        // PA10 gets AF push-pull RX (0xB nibble in CRH bits [11:8]),
        // PA9 starts floating input via the mandatory nibble rewrite.
        unsafe {
            let apb2pcenr = (RCC_BASE + 0x18) as *mut u32;
            core::ptr::write_volatile(
                apb2pcenr,
                core::ptr::read_volatile(apb2pcenr) | (1 << 2) | (1 << 14),
            );
            let crh = (GPIOA_BASE + 0x04) as *mut u32;
            core::ptr::write_volatile(
                crh,
                (core::ptr::read_volatile(crh) & !(0xFu32 << 8)) | (0xBu32 << 8),
            );
            core::ptr::write_volatile(CR1, 0);
            let brr = (PCLK2_HZ + bareboot_protocol::multibus::BOOT_BAUD / 2)
                / bareboot_protocol::multibus::BOOT_BAUD;
            core::ptr::write_volatile(BRR, brr);
            core::ptr::write_volatile(CR1, (1 << 13) | (1 << 3) | (1 << 2)); // UE | TE | RE
        }
        set_up_mode(BusDriveMode::RxIdle);
        de_init();
        Self { baud: bareboot_protocol::multibus::BOOT_BAUD }
    }

    fn clear_errors(&self) {
        // CH32V203 (STM32F1-style) error clear sequence: read SR, then DR.
        // SAFETY: registers are mapped; DR read discards any pending byte.
        unsafe {
            let _sr = core::ptr::read_volatile(SR);
            let _dr = core::ptr::read_volatile(DR);
        }
    }
}

impl UartMultibusHal for Ch32MultibusHal {
    fn set_tx_mode(&mut self, mode: BusDriveMode) {
        set_up_mode(mode);
    }

    fn set_baud(&mut self, baud: u32) {
        self.baud = baud;
        // SAFETY: BRR written only while UE is cleared.
        unsafe {
            let cr1 = core::ptr::read_volatile(CR1);
            core::ptr::write_volatile(CR1, cr1 & !(1 << 13));
            let brr = (PCLK2_HZ + baud.max(1200) / 2) / baud.max(1200);
            core::ptr::write_volatile(BRR, brr);
            core::ptr::write_volatile(CR1, cr1 | (1 << 13));
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        // SAFETY: SR/DR are mapped; DR read only when RXNE is set.
        unsafe {
            let sr = core::ptr::read_volatile(SR);
            if sr & 0x0F != 0 {
                // PE/FE/NE/ORE bits: clear via the SR-then-DR sequence.
                self.clear_errors();
                return None;
            }
            if sr & (1 << 5) != 0 {
                Some((core::ptr::read_volatile(DR) & 0xFF) as u8)
            } else {
                None
            }
        }
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: DR written only after TXE sets.
        unsafe {
            let mut spins = 0u32;
            while (core::ptr::read_volatile(SR) & (1 << 7)) == 0 && spins < 200_000 {
                spins += 1;
            }
            core::ptr::write_volatile(DR, byte as u32);
        }
    }

    fn wait_tx_complete(&mut self) {
        let mut spins = 0u32;
        while unsafe { (core::ptr::read_volatile(SR) & (1 << 6)) == 0 } && spins < 500_000 {
            spins += 1;
        }
    }

    fn set_tx_enable(&mut self, enable: bool) {
        de_write(enable);
    }

    fn flush_tc(&mut self) {
        // USART_STATR.TC (bit 6) asserts only after the final stop bit has
        // left the shift register, so releasing DE here cannot truncate the
        // CRC16 tail.
        self.wait_tx_complete();
    }

    fn clear_rx_errors(&mut self) {
        self.clear_errors();
    }
}
/// Build the multibus `BootPlatform` and run the unified state machine
/// (begins after `hal::init` + safe pins in `platform::run`).
pub fn run_platform(uid: [u8; 12]) -> ! {
    use bareboot_framing::{MultibusNodeState, UartMultibusTransport};
    let transport = UartMultibusTransport::new(
        Ch32MultibusHal::new(),
        0x40,
        bareboot_protocol::multibus::node_uid_from_uid(&uid),
        MultibusNodeState::Bootloader,
    );
    let platform = crate::platform::Ch32Platform {
        transport,
        uid,
        software_version: b"uart-multibus-0.1",
    };
    let mut runner = bareboot_core::BootRunner::<
        crate::platform::Ch32Platform<UartMultibusTransport<Ch32MultibusHal>>,
        { crate::FLASH_PAGE_SIZE },
        { crate::COMMIT_SIZE as usize },
        16,
    >::new(platform);
    runner.run()
}

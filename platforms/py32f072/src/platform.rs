//! PY32F072 `BootPlatform` wiring (sync reference #2).
//!
//! Migrates the PY32F072 target onto the hardware-agnostic `bareboot-core`
//! traits: `FlashRegion` (wrapping the register-level flash), a register-level
//! `BusTransport` (USART1), `TickTimer` (SysTick), `WatchdogFeed` (no-op), and
//! `PinDriver` (no-op), composed into a `BootPlatform` that `BootRunner` drives.
//!
//! Code-only reference: no hardware verification in this change.
//!
//! References upstream: `bareBoot/targets/py32f072/src/flash.rs`,
//! `bareBoot/crates/bareboot-core/src/hal.rs`.

#![cfg(target_arch = "arm")]

use crate::flash::{
    Py32FlashTarget, APP_BASE, APP_END, FLASH_PAGE_SIZE, FLASH_SECTOR_SIZE, MAILBOX_ADDR, GUARD_ADDR,
    RAM_BASE, RAM_END, PY32F072_UID_BASE,
};
use bareboot_core::{
    BootConfig, BootPlatform, BusTransport, CoreError, FlashRegion, FlashTarget,
    PinDriver, PinMode, PollEvent, ResetReason, TickTimer, WatchdogFeed,
};
use bareboot_arch_cortexm::CortexMArch;
use core::ptr::{read_volatile, write_volatile};

const BOOT_WINDOW_MS: u32 = 3000;
const BLOCK_SIZE: usize = 64;
const COMMIT_BASE: u32 = 0x0800_4000; // commit journal sector between bootloader and app (universal layout)
const COMMIT_SIZE: usize = FLASH_SECTOR_SIZE;

/// `FlashRegion` view over the PY32F072 register-level flash.
pub struct Py32FlashRegion {
    base: u32,
    end: u32,
}

impl Py32FlashRegion {
    pub const fn app() -> Self {
        Self { base: APP_BASE, end: APP_END }
    }
    pub const fn commit() -> Self {
        Self { base: COMMIT_BASE, end: COMMIT_BASE + COMMIT_SIZE as u32 }
    }
}

impl FlashRegion for Py32FlashRegion {
    fn page_size(&self) -> usize {
        FLASH_SECTOR_SIZE
    }
    fn region_base(&self) -> u32 {
        self.base
    }
    fn region_end(&self) -> u32 {
        self.end
    }
    fn erase_page(&mut self, addr: u32) -> Result<(), CoreError> {
        let mut f = Py32FlashTarget::new();
        if addr < self.base || addr >= self.end {
            return Err(CoreError::InvalidAddress);
        }
        f.erase_page(addr)
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        let mut f = Py32FlashTarget::new();
        if addr < self.base || addr.saturating_add(data.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        f.write_page_bytes(addr, data)
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        let mut f = Py32FlashTarget::new();
        if addr < self.base || addr.saturating_add(out.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        f.read_bytes(addr, out)
    }
}

/// SysTick 1 ms timer for the boot window.
pub struct Py32SysTick;

impl Py32SysTick {
    pub fn init() -> Self {
        // PY32F072 SysTick at 0xE000E010; reload for 1 ms at 24 MHz.
        const SYST_CSR: *mut u32 = 0xE000_E010 as *mut u32;
        const SYST_RVR: *mut u32 = 0xE000_E014 as *mut u32;
        const SYST_CVR: *mut u32 = 0xE000_E018 as *mut u32;
        unsafe {
            write_volatile(SYST_RVR, 24_000 - 1);
            write_volatile(SYST_CVR, 0);
            write_volatile(SYST_CSR, 0x05);
        }
        Self
    }
}

impl TickTimer for Py32SysTick {
    fn poll_1ms(&mut self) -> bool {
        unsafe { (read_volatile(0xE000_E010 as *const u32) & (1 << 16)) != 0 }
    }
}

/// Register-level USART1 `BusTransport` (basic poll, 115200 8N1).
///
/// Code-only scaffold: framing is expected to be provided by a `StreamFramer`
/// in a later phase; this transport only moves raw bytes.
pub struct Py32UartTransport {
    rx_buf: [u8; 256],
    rx_len: usize,
}

impl Py32UartTransport {
    const USART1_BASE: u32 = 0x4001_3800;
    const CR1: *mut u32 = Self::USART1_BASE as *mut u32;
    const ISR: *const u32 = (Self::USART1_BASE + 0x1C) as *const u32;
    const RDR: *const u32 = (Self::USART1_BASE + 0x24) as *const u32;
    const TDR: *mut u32 = (Self::USART1_BASE + 0x28) as *mut u32;

    pub fn new() -> Self {
        unsafe {
            write_volatile(Self::CR1, 0);
            write_volatile(Self::CR1, (1 << 0) | (1 << 2) | (1 << 3)); // UE | RE | TE
        }
        Self { rx_buf: [0; 256], rx_len: 0 }
    }
}

impl BusTransport for Py32UartTransport {
    fn poll_rx(&mut self, buf: &mut [u8]) -> PollEvent {
        unsafe {
            while (read_volatile(Self::ISR) & (1 << 5)) != 0 {
                let b = (read_volatile(Self::RDR) & 0xFF) as u8;
                if self.rx_len < self.rx_buf.len() {
                    self.rx_buf[self.rx_len] = b;
                    self.rx_len += 1;
                }
            }
        }
        if self.rx_len == 0 {
            return PollEvent::None;
        }
        match bareboot_protocol::scan(&self.rx_buf[..self.rx_len]) {
            bareboot_protocol::FrameParse::Complete { frame_len, .. } => {
                let n = frame_len.min(buf.len());
                buf[..n].copy_from_slice(&self.rx_buf[..n]);
                let rem = self.rx_len - frame_len;
                for i in 0..rem {
                    self.rx_buf[i] = self.rx_buf[frame_len + i];
                }
                self.rx_len = rem;
                PollEvent::Frame(n)
            }
            bareboot_protocol::FrameParse::Invalid { drop } => {
                let d = drop.min(self.rx_len);
                let rem = self.rx_len - d;
                for i in 0..rem {
                    self.rx_buf[i] = self.rx_buf[d + i];
                }
                self.rx_len = rem;
                PollEvent::None
            }
            bareboot_protocol::FrameParse::NeedMore => PollEvent::None,
        }
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), CoreError> {
        for &b in frame {
            unsafe {
                let mut spins = 0u32;
                while (read_volatile(Self::ISR) & (1 << 7)) == 0 && spins < 200_000 {
                    spins += 1;
                }
                write_volatile(Self::TDR, b as u32);
            }
        }
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        unsafe { (read_volatile(Self::ISR) & (1 << 6)) != 0 }
    }
}


/// UART Multibus HAL (feature `uart-multibus`, task 3.3): USART1 with
/// PA10 = DOWN (RX) and PA9 = UP (TX, GPIO-switched floating / open-drain /
/// push-pull). Register layout follows the STM32F0-class USART/GPIO the
/// PY32F072 mirrors (and which `Py32UartTransport` above already assumes);
/// the AF1 pin assignment and RCC clock-enable bits must be confirmed on
/// bench during hardware bring-up (deferred with hardware testing).
#[cfg(feature = "uart-multibus")]
pub struct Py32MultibusHal {
    baud: u32,
}

#[cfg(feature = "uart-multibus")]
impl Py32MultibusHal {
    const USART1_BASE: u32 = 0x4001_3800;
    const CR1: *mut u32 = Self::USART1_BASE as *mut u32;
    const BRR: *mut u32 = (Self::USART1_BASE + 0x0C) as *mut u32;
    const ISR: *const u32 = (Self::USART1_BASE + 0x1C) as *const u32;
    const ICR: *mut u32 = (Self::USART1_BASE + 0x20) as *mut u32;
    const RDR: *const u32 = (Self::USART1_BASE + 0x24) as *const u32;
    const TDR: *mut u32 = (Self::USART1_BASE + 0x28) as *mut u32;
    const GPIOA_BASE: u32 = 0x5000_0000;
    /// Assumed USART clock (matches the SysTick scaffold's 24 MHz); the
    /// real PCLK1USART physiognomy is a bench-verification item.
    const USART_CLK_HZ: u32 = 24_000_000;

    pub fn new() -> Self {
        // SAFETY: RCC/GPIOA/USART1 are mapped peripheral blocks; enables
        // touch only the GPIOA + USART1 clock bits. PA10 (DOWN/RX) is put
        // in AF1, PA9 (UP/TX) starts floating-input with pull-ups off.
        unsafe {
            let rcc = 0x4002_1000u32;
            core::ptr::write_volatile(
                (rcc + 0x14) as *mut u32,
                core::ptr::read_volatile((rcc + 0x14) as *const u32) | (1 << 17),
            );
            core::ptr::write_volatile(
                (rcc + 0x18) as *mut u32,
                core::ptr::read_volatile((rcc + 0x18) as *const u32) | (1 << 14),
            );
            let moder = (Self::GPIOA_BASE + 0x00) as *mut u32;
            let pupdr = (Self::GPIOA_BASE + 0x0C) as *mut u32;
            let afr1 = (Self::GPIOA_BASE + 0x24) as *mut u32;
            // PA10: AF1 (USART1 RX).
            write_volatile(afr1, (read_volatile(afr1) & !(0x0F << 8)) | (1 << 8));
            write_volatile(moder, (read_volatile(moder) & !(0x03 << 20)) | (0x02 << 20));
            // PA9: floating input, no pull (UP idle discipline).
            write_volatile(pupdr, read_volatile(pupdr) & !((0x03 << 18) | (0x03 << 20)));
            write_volatile(moder, read_volatile(moder) & !(0x03 << 18));

            write_volatile(Self::CR1, 0);
            let brr = (Self::USART_CLK_HZ / bareboot_protocol::multibus::BOOT_BAUD).max(16);
            write_volatile(Self::BRR, brr);
            write_volatile(Self::ICR, 0xFFFF_FFFF);
            write_volatile(Self::CR1, (1 << 0) | (1 << 2) | (1 << 3)); // UE | RE | TE
        }
        Self { baud: bareboot_protocol::multibus::BOOT_BAUD }
    }

    fn set_up_mode(mode: bareboot_framing::BusDriveMode) {
        use bareboot_framing::BusDriveMode;
        let moder = (Self::GPIOA_BASE + 0x00) as *mut u32;
        let otyper = (Self::GPIOA_BASE + 0x04) as *mut u32;
        let ospeedr = (Self::GPIOA_BASE + 0x08) as *mut u32;
        let pupdr = (Self::GPIOA_BASE + 0x0C) as *mut u32;
        let afr1 = (Self::GPIOA_BASE + 0x24) as *mut u32;
        // SAFETY: GPIOA registers are mapped/clock-enabled; only PA9's
        // fields are touched, and PUPDR stays cleared (floating UP idle).
        unsafe {
            write_volatile(pupdr, read_volatile(pupdr) & !(0x03 << 18));
            match mode {
                BusDriveMode::RxIdle => {
                    write_volatile(moder, read_volatile(moder) & !(0x03 << 18));
                    write_volatile(otyper, read_volatile(otyper) & !(1u32 << 9));
                }
                BusDriveMode::TxOpenDrain | BusDriveMode::TxPushPull => {
                    write_volatile(afr1, (read_volatile(afr1) & !(0x0F << 4)) | (1 << 4));
                    if mode == BusDriveMode::TxOpenDrain {
                        write_volatile(otyper, read_volatile(otyper) | (1u32 << 9));
                    } else {
                        write_volatile(otyper, read_volatile(otyper) & !(1u32 << 9));
                    }
                    // Medium slew only (01), never very-high.
                    write_volatile(ospeedr, (read_volatile(ospeedr) & !(0x03 << 18)) | (0x01 << 18));
                    write_volatile(moder, (read_volatile(moder) & !(0x03 << 18)) | (0x02 << 18));
                }
            }
        }
    }
}

#[cfg(feature = "uart-multibus")]
impl bareboot_framing::UartMultibusHal for Py32MultibusHal {
    fn set_tx_mode(&mut self, mode: bareboot_framing::BusDriveMode) {
        Self::set_up_mode(mode);
    }

    fn set_baud(&mut self, baud: u32) {
        self.baud = baud;
        // SAFETY: BRR written only while UE is cleared.
        unsafe {
            let cr1 = read_volatile(Self::CR1);
            write_volatile(Self::CR1, cr1 & !1);
            let brr = (Self::USART_CLK_HZ / baud.max(1200)).max(16);
            write_volatile(Self::BRR, brr);
            write_volatile(Self::CR1, cr1 | 1);
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        // SAFETY: USART ISR/RDR are mapped; RDR read only when RXNE is set.
        unsafe {
            let isr = read_volatile(Self::ISR);
            let errs = isr & 0x0F;
            if errs != 0 {
                write_volatile(Self::ICR, errs);
            }
            if isr & (1 << 5) != 0 {
                Some((read_volatile(Self::RDR) & 0xFF) as u8)
            } else {
                None
            }
        }
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: TDR written only after TXE sets.
        unsafe {
            let mut spins = 0u32;
            while (read_volatile(Self::ISR) & (1 << 7)) == 0 && spins < 200_000 {
                spins += 1;
            }
            write_volatile(Self::TDR, byte as u32);
        }
    }

    fn wait_tx_complete(&mut self) {
        // Poll TC, never TXE, before tri-stating UP.
        let mut spins = 0u32;
        while unsafe { (read_volatile(Self::ISR) & (1 << 6)) == 0 } && spins < 500_000 {
            spins += 1;
        }
    }

    fn clear_rx_errors(&mut self) {
        // SAFETY: ICR sticky-error bits mirror ISR positions.
        unsafe {
            let errs = read_volatile(Self::ISR) & 0x0F;
            if errs != 0 {
                write_volatile(Self::ICR, errs);
            }
        }
    }
}

/// Selected bootloader transport: plain UART scaffold by default, the
/// guarded dual-mode multibus transport under `--features uart-multibus`.
#[cfg(feature = "uart-multibus")]
pub type Py32Transport = bareboot_framing::UartMultibusTransport<Py32MultibusHal>;
#[cfg(not(feature = "uart-multibus"))]
pub type Py32Transport = Py32UartTransport;

/// No-op watchdog (PY32F072 IWDG not started in this scaffold).
pub struct Py32NoopWatchdog;

impl WatchdogFeed for Py32NoopWatchdog {
    fn feed(&mut self) {}
}

/// No-op pin driver (safe-pin enforcement deferred to a later phase).
pub struct Py32PinDriver;

impl PinDriver for Py32PinDriver {
    fn configure(&mut self, _port: char, _pin: u8, _mode: PinMode) {}
}

/// PY32F072 `BootPlatform`.
pub struct Py32Platform {
    pub timer: Py32SysTick,
    pub transport: Py32Transport,
}


#[cfg(feature = "uart-multibus")]
fn cfg_software_version() -> &'static [u8] {
    b"uart-multibus-0.1"
}
#[cfg(not(feature = "uart-multibus"))]
fn cfg_software_version() -> &'static [u8] {
    b"dev"
}

impl Py32Platform {
    fn multibus_uid(&self) -> [u8; 12] {
        #[cfg(feature = "uart-multibus")]
        {
            let mut uid = [0u8; 12];
            for i in 0..12 {
                // SAFETY: PY32F072_UID_BASE is the factory UID area in flash.
                uid[i] = unsafe { read_volatile((PY32F072_UID_BASE + i) as *const u8) };
            }
            uid
        }
        #[cfg(not(feature = "uart-multibus"))]
        {
            let _ = PY32F072_UID_BASE;
            [0; 12]
        }
    }
}

impl BootPlatform for Py32Platform {
    type Flash = Py32FlashRegion;
    type CommitFlash = Py32FlashRegion;
    type Transport = Py32Transport;
    type Watchdog = Py32NoopWatchdog;
    type Timer = Py32SysTick;
    type Arch = CortexMArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 0x0001_0100,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_BASE,
            block_size: BLOCK_SIZE,
            mcu_type: b"py32f072",
            software_version: cfg_software_version(),
            uid: self.multibus_uid(),
        }
    }
    fn ram_bounds(&self) -> (u32, u32) {
        (RAM_BASE, RAM_END)
    }
    fn boot_window_ms(&self) -> u32 {
        BOOT_WINDOW_MS
    }
    fn mailbox_addr(&self) -> Option<u32> {
        Some(MAILBOX_ADDR as u32)
    }
    fn boot_loop_guard_addr(&self) -> Option<usize> {
        Some(GUARD_ADDR)
    }
    fn reset_reason(&self) -> ResetReason {
        ResetReason::PowerOn
    }
    fn into_parts(self) -> (Self::Flash, Self::CommitFlash, Self::Transport, Self::Watchdog, Self::Timer) {
        (Py32FlashRegion::app(), Py32FlashRegion::commit(), self.transport, Py32NoopWatchdog, self.timer)
    }
}

#[cfg(feature = "uart-multibus")]
fn cfg_transport() -> Py32Transport {
    // Static fallback address 0x40 until channel-0 discovery assigns one;
    // node_uid hashes the factory UID (read in boot_config's sibling path).
    let mut uid = [0u8; 12];
    for i in 0..12 {
        // SAFETY: PY32F072_UID_BASE is the factory UID area in flash.
        uid[i] = unsafe { read_volatile((PY32F072_UID_BASE + i) as *const u8) };
    }
    bareboot_framing::UartMultibusTransport::new(
        Py32MultibusHal::new(),
        0x40,
        bareboot_protocol::multibus::node_uid_from_uid(&uid),
        bareboot_framing::MultibusNodeState::Bootloader,
    )
}

#[cfg(not(feature = "uart-multibus"))]
fn cfg_transport() -> Py32Transport {
    Py32UartTransport::new()
}

/// Build and run the bootloader state machine.
pub fn run() -> ! {
    let platform = Py32Platform {
        timer: Py32SysTick::init(),
        transport: cfg_transport(),
    };
    let mut runner = bareboot_core::BootRunner::<Py32Platform, { FLASH_PAGE_SIZE }, { COMMIT_SIZE }, 16>::new(platform);
    runner.run()
}
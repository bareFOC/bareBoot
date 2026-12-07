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
    RAM_BASE, RAM_END,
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
    pub transport: Py32UartTransport,
}

impl BootPlatform for Py32Platform {
    type Flash = Py32FlashRegion;
    type CommitFlash = Py32FlashRegion;
    type Transport = Py32UartTransport;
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
            software_version: b"dev",
            uid: [0; 12],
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

/// Build and run the bootloader state machine.
pub fn run() -> ! {
    let platform = Py32Platform {
        timer: Py32SysTick::init(),
        transport: Py32UartTransport::new(),
    };
    let mut runner = bareboot_core::BootRunner::<Py32Platform, { FLASH_PAGE_SIZE }, { COMMIT_SIZE }, 16>::new(platform);
    runner.run()
}
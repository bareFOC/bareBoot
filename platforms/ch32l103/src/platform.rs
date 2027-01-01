//! CH32L103 `BootPlatform` wiring (QingKe V4C, RV32IMAC).
//!
//! Modeled on `bareBoot/platforms/ch32v203/src/platform.rs`, adapted for
//! CH32L103:
//! - Clocks: `ch32_hal::rcc::Config::SYSCLK_FREQ_96MHZ_HSI` (`rcc/v1.rs`:
//!   HSI 8 MHz -> PLL 96 MHz, `apb2_pre = DIV2` -> `PCLK2 = 48 MHz`).
//! - Flash: 256 B fast page erase/program via `ch32_hal::pac::FLASH`
//!   (`PTPG`/`PTER`/`BUFRST`/`BUFLOAD`/`STRT`, matching
//!   `bareBoot/ref/ch32-hal/src/flash/l1.rs`).
//! - UID: 96-bit factory ESIG at `0x1FFF_F7E8` (`ch32-hal/src/signature.rs`).
//! - Transport: `uart-multibus` (default) or `uart-single-wire` (echo-suppressed).

#![cfg(target_arch = "riscv32")]

use crate::{
    APP_BASE, APP_END, COMMIT_BASE, COMMIT_SIZE, ESIG_UID_ADDR, FLASH_PAGE_SIZE, GUARD_ADDR,
    MAILBOX_ADDR, MCU_TYPE, RAM_BASE, RAM_END,
};
use bareboot_arch_riscv::RiscvArch;
use bareboot_core::{
    apply_safe_pins, BootConfig, BootPlatform, BusTransport, CoreError, FlashRegion, PinDriver,
    PinMode, ResetReason, SafePin, TickTimer, WatchdogFeed,
};
use core::sync::atomic::{fence, Ordering};
use embassy_time::{Duration, Instant};

const BLOCK_SIZE: usize = 64;
const BOOT_WINDOW_MS: u32 = 5000;

const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xCDEF_89AB;

/// Initial safe pins applied at platform init via [`apply_safe_pins`].
pub static INITIAL_SAFE_PINS: &[SafePin] = &[];

// ---------------------------------------------------------------------------
// Flash: bounds-checked `FlashRegion` over CH32L103 `pac::FLASH` (l1 fast ops)
// ---------------------------------------------------------------------------

/// Bounds-checked `FlashRegion` over the CH32L103 flash controller.
///
/// Uses the exact `PTPG`/`PTER`/`BUFRST`/`BUFLOAD`/`STRT` sequence verified
/// in `bareBoot/ref/ch32-hal/src/flash/l1.rs` (256 B pages, `BSY`-only wait).
pub struct Ch32l103FlashRegion {
    base: u32,
    end: u32,
    erase_span: usize,
}

impl Ch32l103FlashRegion {
    pub const fn app() -> Self {
        Self {
            base: APP_BASE,
            end: APP_END,
            erase_span: FLASH_PAGE_SIZE,
        }
    }

    pub const fn commit() -> Self {
        Self {
            base: COMMIT_BASE,
            end: COMMIT_BASE + COMMIT_SIZE,
            erase_span: COMMIT_SIZE as usize,
        }
    }

    fn check(&self, addr: u32, len: usize) -> Result<(), CoreError> {
        if addr < self.base || addr.saturating_add(len as u32) > self.end {
            Err(CoreError::InvalidAddress)
        } else {
            Ok(())
        }
    }

    fn wait_ready() -> Result<(), CoreError> {
        loop {
            let sr = ch32_hal::pac::FLASH.statr().read();
            if !sr.bsy() {
                return if sr.wrprterr() {
                    ch32_hal::pac::FLASH.statr().modify(|w| {
                        w.set_wrprterr(true);
                        w.set_eop(true);
                    });
                    Err(CoreError::Flash)
                } else {
                    Ok(())
                };
            }
        }
    }

    fn unlock() {
        let flash = ch32_hal::pac::FLASH;
        if flash.ctlr().read().lock() {
            flash.keyr().write(|w| w.set_keyr(FLASH_KEY1));
            fence(Ordering::SeqCst);
            flash.keyr().write(|w| w.set_keyr(FLASH_KEY2));
            fence(Ordering::SeqCst);
        }
        if flash.ctlr().read().flock() {
            flash.modekeyr().write(|w| w.set_modekeyr(FLASH_KEY1));
            fence(Ordering::SeqCst);
            flash.modekeyr().write(|w| w.set_modekeyr(FLASH_KEY2));
            fence(Ordering::SeqCst);
        }
    }

    fn clear_err() {
        ch32_hal::pac::FLASH.statr().modify(|w| {
            w.set_wrprterr(true);
            w.set_eop(true);
        });
    }

    /// Erase one 256 B hardware page at `addr` (must be page-aligned).
    fn erase_hw_page(addr: u32) -> Result<(), CoreError> {
        let flash = ch32_hal::pac::FLASH;
        Self::unlock();
        Self::wait_ready()?;
        flash.ctlr().modify(|w| w.set_pter(true));
        flash.addr().write(|w| w.set_far(addr));
        fence(Ordering::SeqCst);
        flash.ctlr().modify(|w| w.set_strt(true));
        fence(Ordering::SeqCst);
        let res = Self::wait_ready();
        flash.ctlr().modify(|w| w.set_pter(false));
        Self::clear_err();
        res
    }

    /// Program one 256 B aligned page using `PTPG` + `BUFRST` + 64 x `BUFLOAD`.
    fn program_hw_page(page_addr: u32, buf: &[u8; FLASH_PAGE_SIZE]) -> Result<(), CoreError> {
        let flash = ch32_hal::pac::FLASH;
        Self::unlock();
        Self::wait_ready()?;
        flash.ctlr().modify(|w| w.set_ptpg(true));
        flash.ctlr().modify(|w| w.set_bufrst(true));
        fence(Ordering::SeqCst);
        let res = Self::wait_ready();
        if res.is_err() {
            flash.ctlr().modify(|w| w.set_ptpg(false));
            Self::clear_err();
            return res;
        }

        let mut addr = page_addr;
        for chunk in buf.chunks_exact(4) {
            let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            // SAFETY: `page_addr` is verified within bounds and 256 B aligned.
            // CH32L103 fast page program latches words written into the page
            // address space when `BUFLOAD` is pulsed (`ch32-hal/src/flash/l1.rs`).
            unsafe { core::ptr::write_volatile(addr as *mut u32, word) };
            fence(Ordering::SeqCst);
            flash.ctlr().modify(|w| w.set_bufload(true));
            fence(Ordering::SeqCst);
            if let Err(e) = Self::wait_ready() {
                flash.ctlr().modify(|w| w.set_ptpg(false));
                Self::clear_err();
                return Err(e);
            }
            addr += 4;
        }

        flash.addr().write(|w| w.set_far(page_addr));
        fence(Ordering::SeqCst);
        flash.ctlr().modify(|w| w.set_strt(true));
        fence(Ordering::SeqCst);
        let res = Self::wait_ready();
        flash.ctlr().modify(|w| w.set_ptpg(false));
        Self::clear_err();
        res
    }
}

impl FlashRegion for Ch32l103FlashRegion {
    fn page_size(&self) -> usize {
        self.erase_span
    }
    fn region_base(&self) -> u32 {
        self.base
    }
    fn region_end(&self) -> u32 {
        self.end
    }
    fn erase_page(&mut self, addr: u32) -> Result<(), CoreError> {
        self.check(addr, self.erase_span)?;
        let mut off = 0usize;
        while off < self.erase_span {
            Self::erase_hw_page(addr + off as u32)?;
            off += FLASH_PAGE_SIZE;
        }
        Ok(())
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        self.check(addr, data.len())?;
        let mut written = 0usize;
        while written < data.len() {
            let cur = addr + written as u32;
            let page_addr = cur & !(FLASH_PAGE_SIZE as u32 - 1);
            let page_off = (cur - page_addr) as usize;
            let copy_len = (FLASH_PAGE_SIZE - page_off).min(data.len() - written);

            let mut page_buf = [0xFFu8; FLASH_PAGE_SIZE];
            // Preserve existing bytes in the target page outside `[page_off..page_off+copy_len]`.
            self.read_bytes(page_addr, &mut page_buf)?;
            page_buf[page_off..page_off + copy_len]
                .copy_from_slice(&data[written..written + copy_len]);
            Self::program_hw_page(page_addr, &page_buf)?;
            written += copy_len;
        }
        Ok(())
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        self.check(addr, out.len())?;
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: bounds-checked flash window above; CH32L103 flash reads
            // are direct-mapped loads.
            *b = unsafe { core::ptr::read_volatile((addr + i as u32) as *const u8) };
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tick timer / watchdog / safe pins
// ---------------------------------------------------------------------------

/// 1 ms tick over `embassy_time::Instant`.
pub struct Ch32l103TickTimer {
    next: Instant,
}

impl Ch32l103TickTimer {
    pub fn new() -> Self {
        Self {
            next: Instant::now() + Duration::from_millis(1),
        }
    }
}

impl TickTimer for Ch32l103TickTimer {
    fn poll_1ms(&mut self) -> bool {
        let now = Instant::now();
        if now >= self.next {
            self.next += Duration::from_millis(1);
            if self.next <= now {
                self.next = now + Duration::from_millis(1);
            }
            true
        } else {
            false
        }
    }
}

/// Watchdog feed hook (IWDG KR register). Never started by the bootloader so
/// applications that do not feed it are not reset across the jump.
pub struct Ch32l103WatchdogFeed {
    started: bool,
}

impl WatchdogFeed for Ch32l103WatchdogFeed {
    fn feed(&mut self) {
        if self.started {
            // SAFETY: IWDG_KR (0x4000_3000) reload key 0xAAAA.
            unsafe { core::ptr::write_volatile(0x4000_3000 as *mut u32, 0xAAAA) };
        }
    }
}

/// `PinDriver` over CH32L103 GPIO registers (`CRL`/`CRH` + `BSRR`).
pub struct Ch32l103PinDriver;

impl PinDriver for Ch32l103PinDriver {
    fn configure(&mut self, port: char, pin: u8, mode: PinMode) {
        let (gpio_base, clock_bit) = match port {
            'A' => (0x4001_0800u32, 1 << 2),
            'B' => (0x4001_0C00u32, 1 << 3),
            'C' => (0x4001_1000u32, 1 << 4),
            'D' => (0x4001_1400u32, 1 << 5),
            _ => return,
        };
        if pin > 15 {
            return;
        }
        // SAFETY: fixed RCC/GPIO register windows for CH32L103; clock enable
        // precedes any pad access.
        unsafe {
            let apb2pcenr = 0x4002_1018 as *mut u32;
            core::ptr::write_volatile(
                apb2pcenr,
                core::ptr::read_volatile(apb2pcenr) | clock_bit,
            );
            let cfg_reg = (gpio_base + if pin < 8 { 0x00 } else { 0x04 }) as *mut u32;
            let shift = ((pin % 8) as u32) * 4;
            let mask: u32 = 0xF << shift;
            let cfg_bits: u32 = match mode {
                PinMode::OutputLow | PinMode::OutputHigh => 0b0010 << shift,
                PinMode::InputPullUp | PinMode::InputPullDown => 0b1000 << shift,
            };
            let cur = core::ptr::read_volatile(cfg_reg);
            core::ptr::write_volatile(cfg_reg, (cur & !mask) | cfg_bits);
            match mode {
                PinMode::OutputLow => {
                    core::ptr::write_volatile((gpio_base + 0x10) as *mut u32, 1u32 << (pin + 16));
                }
                PinMode::OutputHigh | PinMode::InputPullUp => {
                    core::ptr::write_volatile((gpio_base + 0x10) as *mut u32, 1u32 << pin);
                }
                PinMode::InputPullDown => {
                    core::ptr::write_volatile((gpio_base + 0x10) as *mut u32, 1u32 << (pin + 16));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// BootPlatform
// ---------------------------------------------------------------------------

/// CH32L103 `BootPlatform`: `pac::FLASH` app/commit regions, `BusTransport`
/// (`uart-multibus` / `uart-single-wire`), embassy-time tick, unstarted IWDG
/// feed hook, RISC-V arch.
pub struct Ch32l103Platform<T> {
    pub transport: T,
    pub uid: [u8; 12],
    pub software_version: &'static [u8],
}

impl<T: BusTransport> BootPlatform for Ch32l103Platform<T> {
    type Flash = Ch32l103FlashRegion;
    type CommitFlash = Ch32l103FlashRegion;
    type Transport = T;
    type Watchdog = Ch32l103WatchdogFeed;
    type Timer = Ch32l103TickTimer;
    type Arch = RiscvArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 0x0001_0100,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_BASE,
            block_size: BLOCK_SIZE,
            mcu_type: MCU_TYPE,
            software_version: self.software_version,
            uid: self.uid,
        }
    }

    fn ram_bounds(&self) -> (u32, u32) {
        (RAM_BASE, RAM_END)
    }

    fn boot_window_ms(&self) -> u32 {
        BOOT_WINDOW_MS
    }

    fn mailbox_addr(&self) -> Option<u32> {
        Some(MAILBOX_ADDR)
    }

    fn boot_loop_guard_addr(&self) -> Option<usize> {
        Some(GUARD_ADDR)
    }

    fn reset_reason(&self) -> ResetReason {
        ResetReason::PowerOn
    }

    fn into_parts(
        self,
    ) -> (
        Self::Flash,
        Self::CommitFlash,
        Self::Transport,
        Self::Watchdog,
        Self::Timer,
    ) {
        (
            Ch32l103FlashRegion::app(),
            Ch32l103FlashRegion::commit(),
            self.transport,
            Ch32l103WatchdogFeed { started: false },
            Ch32l103TickTimer::new(),
        )
    }
}

/// Build the platform and run the unified bootloader state machine.
pub fn run() -> ! {
    // RCC v1 (`bareBoot/ref/ch32-hal/src/rcc/v1.rs`):
    // HSI 8 MHz -> PLL 96 MHz, AHB DIV1 (96 MHz), APB1/APB2 DIV2 (48 MHz).
    let _p = ch32_hal::init(ch32_hal::Config {
        rcc: ch32_hal::rcc::Config::SYSCLK_FREQ_96MHZ_HSI,
        ..Default::default()
    });

    apply_safe_pins(INITIAL_SAFE_PINS, &mut Ch32l103PinDriver);

    let mut uid = [0u8; 12];
    for (i, b) in uid.iter_mut().enumerate() {
        // SAFETY: fixed ESIG UID window `0x1FFF_F7E8` (12 bytes), always mapped.
        *b = unsafe { core::ptr::read_volatile((ESIG_UID_ADDR + i as u32) as *const u8) };
    }

    #[cfg(feature = "uart-multibus")]
    {
        crate::multibus::run_platform(uid)
    }

    #[cfg(not(feature = "uart-multibus"))]
    {
        compile_error!(
            "bareboot-ch32l103 currently requires the `uart-multibus` or `uart-single-wire` feature"
        );
    }
}

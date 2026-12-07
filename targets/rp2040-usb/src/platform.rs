//! RP2040 `BootPlatform` wiring (sync USB reference target #3b).
//!
//! Same migration as RP2350 (`targets/rp2350-usb/src/platform.rs`): core
//! `BootRunner` over a `BootPlatform` with QSPI app/commit flash regions,
//! embassy-time tick, unstarted watchdog feed hook, `PinDriver` safe pins
//! at init, and `CortexMArch`. Transports: USB CDC (default, via the
//! synchronous `EmbassyUsbBridge` + `UsbCdcTransport`) or UART Multibus
//! (feature `uart-multibus`, via `crate::multibus`).
//!
//! Commit-journal reconciliation: the core `MonotonicCommitJournal`
//! format is authoritative; the former RP-local `commit_state` codec is
//! removed (old records decode as invalid → recovery → one reflash).
//! Code-only verification in this change: cross-compile for
//! `thumbv6m-none-eabi` within the 28 KiB code slot.
//!
//! References upstream: `bareBoot/targets/rp2040-usb/src/main.rs`
//! (pre-migration dispatch loop), `bareBoot/crates/bareboot-core/src/hal.rs`,
//! `bareBoot/crates/bareboot-framing/src/lib.rs` (`UsbCdcTransport`),
//! `bareBoot/targets/rp2350-usb/src/platform.rs` (sibling implementation).

#![cfg(target_arch = "arm")]

use crate::boot::{
    mailbox_from_initial_sp, APP_BASE, APP_END, BOOTLOADER_XIP, COMMIT_STATE_XIP, RAM_BASE,
    RAM_END,
};
use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{
    apply_safe_pins, BootConfig, BootPlatform, BusTransport, CoreError, FlashRegion, PinDriver,
    PinMode, ResetReason, SafePin, TickTimer, WatchdogFeed,
};
use bareboot_framing::{UsbCdcDevice, UsbCdcTransport};
use core::cell::UnsafeCell;
use core::future::Future;
use core::task::{Context, Poll, Waker};
use embassy_rp::bind_interrupts;
use embassy_rp::flash::{Blocking, Flash, FLASH_BASE};
use embassy_rp::gpio::{AnyPin, Input, Level, Output, Pull};
use embassy_rp::peripherals::{FLASH, USB};
use embassy_rp::usb::{Driver, InterruptHandler};
use embassy_rp::Peri;
use embassy_time::{Duration, Instant};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State as CdcAcmState};
use embassy_usb::{Builder, UsbDevice};
use static_cell::StaticCell;

const FLASH_SIZE: usize = 2 * 1024 * 1024;
const PAGE_SIZE: usize = 4096;
const BLOCK_SIZE: usize = 64;
const BOOT_WINDOW_MS: u32 = 5000;
const COMMIT_SIZE: usize = 4096;
const COMMIT_ALIGN: usize = 16;
const USB_MTU: usize = 64;
/// Uncached XIP alias on RP2040, used for fresh flash reads after programming.
const XIP_NOCACHE_BASE: u32 = 0x1300_0000;

/// QSPI flash driver type shared by both regions (see `RpFlashRegion`).
pub type SharedFlash = UnsafeCell<Flash<'static, FLASH, Blocking, FLASH_SIZE>>;

/// Initial safe pins applied at platform init via [`apply_safe_pins`].
/// Empty until board cfg generation supplies `initial_pins` (non-goal of
/// the unification change); [`RpPinDriver`] is fully functional.
pub static INITIAL_SAFE_PINS: &[SafePin] = &[];

// ---------------------------------------------------------------------------
// Flash: one QSPI peripheral, two `FlashRegion` views (app + commit journal)
// ---------------------------------------------------------------------------

/// `FlashRegion` view over the shared embassy-rp QSPI flash driver.
/// Reads go through the uncached XIP alias (fresh readback after
/// programming), which the `embedded-storage` cached-alias read cannot
/// guarantee — same rationale as the RP2350 target.
pub struct RpFlashRegion {
    flash: *mut SharedFlash,
    base: u32,
    end: u32,
}

impl RpFlashRegion {
    pub const fn new(flash: *mut SharedFlash, base: u32, end: u32) -> Self {
        Self { flash, base, end }
    }

    /// Shared mutable access to the single QSPI flash driver.
    ///
    /// # Safety
    /// `BootRunner` is a single-threaded synchronous loop: the app and
    /// commit region views are never used concurrently, and no other code
    /// touches the flash while the runner owns it. The cell is created in
    /// `run()` and outlives the runner (`run()` never returns).
    fn flash_mut(&self) -> &mut Flash<'static, FLASH, Blocking, FLASH_SIZE> {
        // SAFETY: see [`RpFlashRegion::flash_mut`] contract above.
        unsafe { &mut *(*self.flash).get() }
    }

    fn checked_offset(&self, addr: u32, len: usize) -> Result<u32, CoreError> {
        if addr < self.base || addr.saturating_add(len as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        addr.checked_sub(FLASH_BASE as u32)
            .ok_or(CoreError::InvalidAddress)
    }
}

impl FlashRegion for RpFlashRegion {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }
    fn region_base(&self) -> u32 {
        self.base
    }
    fn region_end(&self) -> u32 {
        self.end
    }
    fn erase_page(&mut self, addr: u32) -> Result<(), CoreError> {
        let offset = self.checked_offset(addr, PAGE_SIZE)?;
        if offset % PAGE_SIZE as u32 != 0 {
            return Err(CoreError::InvalidAddress);
        }
        self.flash_mut()
            .blocking_erase(offset, offset + PAGE_SIZE as u32)
            .map_err(|_| CoreError::Flash)
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        let offset = self.checked_offset(addr, data.len())?;
        self.flash_mut()
            .blocking_write(offset, data)
            .map_err(|_| CoreError::Flash)
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        let offset = self.checked_offset(addr, out.len())?;
        let nocache = XIP_NOCACHE_BASE + offset;
        for (i, byte) in out.iter_mut().enumerate() {
            // SAFETY: `nocache` is inside this region's bounds-checked flash
            // window for the whole transfer (checked above).
            *byte = unsafe { core::ptr::read_volatile((nocache + i as u32) as *const u8) };
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// embassy-usb CDC-ACM -> synchronous `UsbCdcDevice` bridge
// ---------------------------------------------------------------------------

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => InterruptHandler<USB>;
});

/// Synchronous bridge from embassy-usb CDC-ACM to `UsbCdcDevice`.
/// Identical architecture and pinning invariant to the RP2350 bridge:
/// the single `UsbDevice::run()` future is stored and polled manually
/// with a no-op waker from `BootRunner`'s loop; endpoint futures are
/// created fresh per call and are drop-safe before completion on
/// embassy-rp endpoints (copy happens only in the completing poll).
pub struct EmbassyUsbBridge<'d, D, Fut>
where
    D: embassy_usb::driver::Driver<'d>,
    Fut: Future + 'd,
{
    class: CdcAcmClass<'d, D>,
    runner: Fut,
}

impl<'d, D, Fut> EmbassyUsbBridge<'d, D, Fut>
where
    D: embassy_usb::driver::Driver<'d>,
    Fut: Future + 'd,
{
    /// Create the bridge, taking ownership of the one-and-only
    /// `UsbDevice::run()` future (caller passes `usb.run()`; the
    /// `UsbDevice` is parked in a `StaticCell` and outlives the bridge).
    pub fn new(class: CdcAcmClass<'d, D>, runner: Fut) -> Self {
        Self { class, runner }
    }

    fn poll_runner(&mut self) {
        let waker = Waker::noop();
        // SAFETY (pinning invariant): all moves into the transport /
        // platform / runner complete inside `BootRunner::new`, before the
        // first poll; the runner then owns the bridge at a fixed stack
        // address, and the run future is never dropped before the jump.
        let _ = unsafe { core::pin::Pin::new_unchecked(&mut self.runner) }
            .poll(&mut Context::from_waker(waker));
    }
}

impl<'d, D, Fut> UsbCdcDevice for EmbassyUsbBridge<'d, D, Fut>
where
    D: embassy_usb::driver::Driver<'d>,
    Fut: Future + 'd,
{
    fn poll(&mut self) {
        self.poll_runner();
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        self.poll_runner();
        let waker = Waker::noop();
        let mut fut = self.class.read_packet(buf);
        // SAFETY: fresh local future polled in place; not moved while pinned.
        match unsafe { core::pin::Pin::new_unchecked(&mut fut) }
            .poll(&mut Context::from_waker(waker))
        {
            Poll::Ready(Ok(n)) => n,
            _ => 0,
        }
    }

    fn write(&mut self, buf: &[u8]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        self.poll_runner();
        let n = buf.len().min(USB_MTU);
        let waker = Waker::noop();
        let mut fut = self.class.write_packet(&buf[..n]);
        // SAFETY: fresh local future polled in place; not moved while pinned.
        match unsafe { core::pin::Pin::new_unchecked(&mut fut) }
            .poll(&mut Context::from_waker(waker))
        {
            Poll::Ready(Ok(())) => n,
            _ => 0,
        }
    }

    fn disconnect(&mut self) {
        for _ in 0..16 {
            self.poll_runner();
        }
        // Drop the USB pull-up (USBCTRL_REGS SIE_CTRL, PULLUP_EN bit 16)
        // so the host sees no phantom device after the jump.
        const USB_SIE_CTRL: *mut u32 = (0x5011_0000 + 0x4C) as *mut u32;
        // SAFETY: fixed USBCTRL register documented above; synchronous
        // single-core context at jump time.
        unsafe {
            let val = core::ptr::read_volatile(USB_SIE_CTRL);
            core::ptr::write_volatile(USB_SIE_CTRL, val & !(1 << 16));
        }
    }
}

// ---------------------------------------------------------------------------
// Tick timer / watchdog / safe pins
// ---------------------------------------------------------------------------

/// 1 ms tick over `embassy_time::Instant`.
pub struct RpTickTimer {
    next: Instant,
}

impl RpTickTimer {
    pub fn new() -> Self {
        Self {
            next: Instant::now() + Duration::from_millis(1),
        }
    }
}

impl TickTimer for RpTickTimer {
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

/// Watchdog feed hook. The bootloader deliberately does not start the
/// hardware watchdog (same rationale as RP2350: a watchdog left running
/// across the jump would reset applications that do not feed it).
pub struct RpWatchdogFeed {
    wd: embassy_rp::watchdog::Watchdog,
    started: bool,
}

impl RpWatchdogFeed {
    pub fn new(wd: embassy_rp::watchdog::Watchdog) -> Self {
        Self { wd, started: false }
    }
}

impl WatchdogFeed for RpWatchdogFeed {
    fn feed(&mut self) {
        if self.started {
            self.wd.feed(Duration::from_millis(8000));
        }
    }
}

/// `PinDriver` over embassy-rp GPIO (`AnyPin::steal` + `Output`/`Input`).
/// Port `'A'` = GPIO bank 0 (GPIO0..=29); bank 1 does not exist on RP2040.
/// Tokens are leaked (`core::mem::forget`) so embassy-rp `Flex` drop does
/// not disconnect the configured pad.
pub struct RpPinDriver;

impl PinDriver for RpPinDriver {
    fn configure(&mut self, port: char, pin: u8, mode: PinMode) {
        if port != 'A' || pin > 29 {
            return;
        }
        // SAFETY: single-threaded platform init; each pin stolen exactly
        // once here and its token leaked so the pad state persists.
        let any: Peri<'static, AnyPin> = unsafe { AnyPin::steal(pin) };
        match mode {
            PinMode::OutputLow => core::mem::forget(Output::new(any, Level::Low)),
            PinMode::OutputHigh => core::mem::forget(Output::new(any, Level::High)),
            PinMode::InputPullUp => core::mem::forget(Input::new(any, Pull::Up)),
            PinMode::InputPullDown => core::mem::forget(Input::new(any, Pull::Down)),
        }
    }
}

// ---------------------------------------------------------------------------
// BootPlatform (transport-generic: USB CDC or UART Multibus)
// ---------------------------------------------------------------------------

/// RP2040 `BootPlatform`: QSPI app/commit regions, a `BusTransport`,
/// embassy-time tick, unstarted watchdog feed, Cortex-M arch.
pub struct RpPlatform<T> {
    pub app: RpFlashRegion,
    pub commit: RpFlashRegion,
    pub transport: T,
    pub watchdog: RpWatchdogFeed,
    pub timer: RpTickTimer,
    pub uid: [u8; 12],
    pub legacy_cookie: Option<usize>,
    pub software_version: &'static [u8],
}

impl<T: BusTransport> BootPlatform for RpPlatform<T> {
    type Flash = RpFlashRegion;
    type CommitFlash = RpFlashRegion;
    type Transport = T;
    type Watchdog = RpWatchdogFeed;
    type Timer = RpTickTimer;
    type Arch = CortexMArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 0x0001_0100,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_STATE_XIP,
            block_size: BLOCK_SIZE,
            mcu_type: b"rp2040",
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

    fn legacy_cookie_addr(&self) -> Option<u32> {
        self.legacy_cookie.map(|a| a as u32)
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
            self.app,
            self.commit,
            self.transport,
            self.watchdog,
            self.timer,
        )
    }
}

/// Flash page / commit geometry shared by both transport instantiations.
pub const PAGE: usize = PAGE_SIZE;
/// Commit journal sector size const-generic for `BootRunner`.
pub const COMMIT_SECTOR: usize = COMMIT_SIZE;
/// Commit journal slot alignment const-generic for `BootRunner`.
pub const COMMIT_SLOT_ALIGN: usize = COMMIT_ALIGN;

fn flash_read_u32(addr: u32) -> u32 {
    let nocache = XIP_NOCACHE_BASE + (addr - FLASH_BASE as u32);
    // SAFETY: fixed bootloader vector word at `BOOTLOADER_XIP` via the
    // uncached alias; always a valid flash address.
    unsafe { core::ptr::read_volatile(nocache as *const u32) }
}

/// Build the platform and run the unified bootloader state machine.
/// Preserves the 5 s boot window and cookie-recovery entry; a valid
/// committed app now waits out the window (or host activity) instead of
/// the pre-migration instant jump (unified-runner behavior, as RP2350).
pub fn run() -> ! {
    let initial_sp = flash_read_u32(BOOTLOADER_XIP);
    let mailbox = mailbox_from_initial_sp(initial_sp);

    let mut hal_config = embassy_rp::config::Config::default();
    hal_config.clocks.rosc = None;
    let p = embassy_rp::init(hal_config);

    apply_safe_pins(INITIAL_SAFE_PINS, &mut RpPinDriver);

    // QSPI flash + RUID (RP2040 unique ID command 0x4B, zero-padded to 12 B).
    let mut flash = Flash::<_, Blocking, FLASH_SIZE>::new_blocking(p.FLASH);
    let mut uid = [0u8; 12];
    {
        let mut ruid = [0u8; 8];
        let _ = flash.blocking_unique_id(&mut ruid);
        uid[..8].copy_from_slice(&ruid);
    }
    // `run()` never returns, so this stack cell outlives every region view.
    let shared = UnsafeCell::new(flash);
    let shared_ptr = &shared as *const SharedFlash as *mut SharedFlash;
    let watchdog = RpWatchdogFeed::new(embassy_rp::watchdog::Watchdog::new(p.WATCHDOG));

    // UART Multibus profile (feature `uart-multibus`): same platform core,
    // PL011 split-segment transport instead of USB CDC.
    #[cfg(feature = "uart-multibus")]
    {
        crate::multibus::run_platform(shared_ptr, watchdog, RpTickTimer::new(), uid, mailbox)
    }

    #[cfg(not(feature = "uart-multibus"))]
    {
        let driver = Driver::new(p.USB, Irqs);
        let mut config = embassy_usb::Config::new(0x1d50, 0x6177);
        config.manufacturer = Some("BareBoot");
        config.product = Some("BareBoot RP2040");
        config.serial_number = Some("0001");
        config.max_power = 100;
        config.max_packet_size_0 = 64;

        static CONFIG_DESC: StaticCell<[u8; 1024]> = StaticCell::new();
        static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
        static CONTROL_BUF: StaticCell<[u8; 256]> = StaticCell::new();
        static CDC_STATE: StaticCell<CdcAcmState> = StaticCell::new();
        static USB_DEVICE: StaticCell<UsbDevice<'static, Driver<'static, USB>>> =
            StaticCell::new();

        let config_desc = CONFIG_DESC.init([0; 1024]);
        let bos_desc = BOS_DESC.init([0; 256]);
        let control_buf = CONTROL_BUF.init([0; 256]);
        let cdc_state = CDC_STATE.init(CdcAcmState::new());

        let mut builder = Builder::new(
            driver,
            config,
            config_desc,
            bos_desc,
            &mut [],
            control_buf,
        );
        let class = CdcAcmClass::new(&mut builder, cdc_state, USB_MTU as u16);
        let usb: &'static mut UsbDevice<'static, Driver<'static, USB>> =
            USB_DEVICE.init(builder.build());
        let bridge = EmbassyUsbBridge::new(class, usb.run());

        let platform = RpPlatform {
            app: RpFlashRegion::new(shared_ptr, APP_BASE, APP_END),
            commit: RpFlashRegion::new(
                shared_ptr,
                COMMIT_STATE_XIP,
                COMMIT_STATE_XIP + COMMIT_SIZE as u32,
            ),
            transport: UsbCdcTransport::<_, { bareboot_protocol::MAX_FRAME_BYTES * 2 }>::new(
                bridge, 50,
            ),
            watchdog,
            timer: RpTickTimer::new(),
            uid,
            legacy_cookie: mailbox,
            software_version: b"dev",
        };
        let mut runner =
            bareboot_core::BootRunner::<RpPlatform<_>, PAGE, COMMIT_SECTOR, COMMIT_SLOT_ALIGN>::new(
                platform,
            );
        runner.run()
    }
}

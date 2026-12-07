//! RP2350 `BootPlatform` wiring (sync USB reference target #3).
//!
//! Migrates the RP2350 target onto the hardware-agnostic `bareboot-core`
//! traits: a `FlashRegion` pair (app + commit journal) over the single
//! embassy-rp QSPI `Flash`, the generic `UsbCdcTransport` from
//! `bareboot-framing` over a synchronous bridge to embassy-usb CDC-ACM, a
//! `TickTimer` over `embassy_time`, a `WatchdogFeed` hook, and a `PinDriver`
//! applying `apply_safe_pins` at platform init, composed into a
//! `BootPlatform` that `BootRunner` drives (5 s boot window, cookie-recovery
//! entry preserved — see `run()`).
//!
//! Commit-journal reconciliation: the core `MonotonicCommitJournal` format
//! (`bareboot-core::commit`, magic `BBST` + state `0x4242_0001/2` + len +
//! CRC32) is authoritative. The previous RP-local `commit_state` codec
//! (state words 1/2 with complement words) is removed; its first record
//! decodes as `Invalid` under the core journal, so an app flashed by the
//! old bootloader lands in recovery (never boots torn) and must be
//! reflashed once through the new bootloader. See `bareBoot/README.md`.
//!
//! Code-only verification in this change (no hardware on the bench):
//! cross-compile for `thumbv8m.main-none-eabihf` within the 28 KiB slot.
//!
//! References upstream: `bareBoot/targets/rp2350-usb/src/main.rs` (pre-
//! migration dispatch loop, `IMAGE_DEFINITION` in the binary `main.rs`),
//! `bareBoot/crates/bareboot-core/src/hal.rs`,
//! `bareBoot/crates/bareboot-framing/src/lib.rs` (`UsbCdcTransport`),
//! `bareBoot/targets/py32f072/src/platform.rs` (structure mirrored).

#![cfg(target_arch = "arm")]

use crate::boot::{
    mailbox_from_initial_sp, APP_BASE, APP_END, BOOTLOADER_XIP, COMMIT_STATE_XIP, RAM_BASE,
    RAM_END,
};
use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{
    apply_safe_pins, BootConfig, BootPlatform, CoreError, FlashRegion, PinDriver, PinMode,
    ResetReason, SafePin, TickTimer, WatchdogFeed,
};
use bareboot_framing::{UsbCdcDevice, UsbCdcTransport};
use core::cell::UnsafeCell;
use core::future::Future;
use core::task::{Context, Poll, Waker};
use embassy_rp::bind_interrupts;
use embassy_rp::flash::{Blocking, Flash, FLASH_BASE};
use embassy_rp::gpio::{AnyPin, Input, Level, Output, Pull};
use embassy_rp::otp::OTP_DATA_RAW_BASE;
use embassy_rp::peripherals::{FLASH, USB};
use embassy_rp::usb::{Driver, InterruptHandler};
use embassy_rp::Peri;
use embassy_time::{Duration, Instant};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State as CdcAcmState};
use embassy_usb::{Builder, UsbDevice};
use static_cell::StaticCell;

const FLASH_SIZE: usize = 4 * 1024 * 1024;
const PAGE_SIZE: usize = 4096;
const BLOCK_SIZE: usize = 64;
const BOOT_WINDOW_MS: u32 = 5000;
const COMMIT_SIZE: usize = 4096;
const COMMIT_ALIGN: usize = 16;
const USB_MTU: usize = 64;
/// Uncached XIP alias on RP2350, used for fresh flash reads after programming
/// (preserved from the pre-migration target: cached-alias reads can be stale
/// immediately after a program operation).
const XIP_NOCACHE_BASE: u32 = 0x1400_0000;

/// Initial safe pins applied at platform init via [`apply_safe_pins`].
///
/// Empty: board-specific `initial_pins` lists are synthesized from
/// `bareboot.cfg` at generation time (a non-goal of the unification change);
/// [`RpPinDriver`] is fully functional so populating this list is the only
/// step needed when a board definition supplies pins.
pub static INITIAL_SAFE_PINS: &[SafePin] = &[];

// ---------------------------------------------------------------------------
// Flash: one QSPI peripheral, two `FlashRegion` views (app + commit journal)
// ---------------------------------------------------------------------------

/// `FlashRegion` view over the shared embassy-rp QSPI flash driver.
///
/// `NorFlashRegion` is not used here (design decision #1 in
/// `openspec/changes/bareboot-platform-unification/design.md` allows a
/// target `FlashRegion` where the generic adapter cannot express the
/// hardware contract): reads must go through the uncached XIP alias so
/// readback after programming is never served stale cache lines, which
/// `embedded-storage` `ReadNorFlash` (cached alias) cannot guarantee.
pub struct RpFlashRegion {
    flash: *mut UnsafeCell<Flash<'static, FLASH, Blocking, FLASH_SIZE>>,
    base: u32,
    end: u32,
}

impl RpFlashRegion {
    pub const fn new(
        flash: *mut UnsafeCell<Flash<'static, FLASH, Blocking, FLASH_SIZE>>,
        base: u32,
        end: u32,
    ) -> Self {
        Self { flash, base, end }
    }

    /// Shared mutable access to the single QSPI flash driver.
    ///
    /// # Safety
    /// `BootRunner` is a single-threaded synchronous loop: the app and
    /// commit region views are never used concurrently, and no other code
    /// touches the flash while the runner owns it. The pointer is created
    /// once in `run()` from a stack `UnsafeCell` that outlives the runner.
    fn flash_mut(&self) -> &mut Flash<'static, FLASH, Blocking, FLASH_SIZE> {
        // SAFETY: see [`RpFlashRegion::flash_mut`] contract above — exclusive
        // access is guaranteed by the single-threaded runner ownership.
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

/// Synchronous bridge from embassy-usb CDC-ACM to the `UsbCdcDevice` trait.
///
/// Approach: the `UsbDevice::run()` future is created exactly once and
/// stored pinned-by-construction in the bridge (embassy-usb documents that
/// dropping/recreating the run future can leave the bus in an invalid
/// state; it is never dropped here — after `prepare_for_jump` the image is
/// replaced by the application). Every `poll()`/`read()`/`write()` call
/// polls the runner future once with a no-op waker, exactly the progress
/// an executor would make, driven from `BootRunner`'s synchronous loop.
/// The endpoint `read_packet`/`write_packet` futures are likewise created
/// fresh and polled once per call: on RP2350 both are drop-safe before
/// completion (they copy into/out of DPRAM only in the poll that returns
/// `Ready`), so a `Pending` poll consumes nothing and the caller retries
/// the same buffer — matching `UsbCdcTransport`'s retry contract.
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
    /// `UsbDevice::run()` future (the `UsbDevice` it borrows must outlive
    /// the bridge; callers park it in a `StaticCell`). The caller passes
    /// `usb.run()` directly so the opaque future type is inferred, never
    /// named.
    pub fn new(class: CdcAcmClass<'d, D>, runner: Fut) -> Self {
        EmbassyUsbBridge { class, runner }
    }

    fn poll_runner(&mut self) {
        let waker = Waker::noop();
        // SAFETY (pinning invariant): the bridge is fully assembled — every move
        // into `UsbCdcTransport`/`RpPlatform`/`BootRunner` completes inside
        // `BootRunner::new`, before the first poll — and the runner then owns
        // it at a fixed stack address for the rest of the boot. The opaque
        // `run()` future is never moved after its first poll, and never
        // dropped before the jump replaces the image. Polling through
        // `new_unchecked` therefore upholds the pin contract; the future's
        // captured references point at the `StaticCell`-parked `UsbDevice`,
        // not at the future itself.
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
        // SAFETY: `fut` is a fresh local created and polled in place here; it is
        // not moved while pinned and is dropped at the end of the call
        // (drop-safe on RP endpoints before completion — see type docs).
        match unsafe { core::pin::Pin::new_unchecked(&mut fut) }.poll(&mut Context::from_waker(waker)) {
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
        // SAFETY: `fut` is a fresh local created and polled in place here; it is
        // not moved while pinned and is dropped at the end of the call
        // (drop-safe on RP endpoints before completion — see type docs).
        match unsafe { core::pin::Pin::new_unchecked(&mut fut) }.poll(&mut Context::from_waker(waker)) {
            Poll::Ready(Ok(())) => n,
            _ => 0,
        }
    }

    fn disconnect(&mut self) {
        for _ in 0..16 {
            self.poll_runner();
        }
        // Drop the USB pull-up so the host does not see a phantom device
        // after the jump (USBCTRL_REGS SIE_CTRL, PULLUP_EN = bit 16;
        // preserved from the pre-migration cleandown).
        const USB_SIE_CTRL: *mut u32 = (0x5011_0000 + 0x4C) as *mut u32;
        // SAFETY: fixed USBCTRL register documented above; single-core
        // synchronous context at jump time, interrupts already cleared by
        // `CortexMArch::jump_to_app` ordering in `BootRunner::run`.
        unsafe {
            let val = core::ptr::read_volatile(USB_SIE_CTRL);
            core::ptr::write_volatile(USB_SIE_CTRL, val & !(1 << 16));
        }
    }
}

// ---------------------------------------------------------------------------
// Tick timer / watchdog / safe pins
// ---------------------------------------------------------------------------

/// 1 ms tick over `embassy_time::Instant` (driver installed by
/// `embassy_rp::init` + the executor entry, as in the pre-migration target).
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

/// Watchdog feed hook. The bootloader deliberately does **not** start the
/// hardware watchdog: the pre-migration target ran watchdog-free, and a
/// watchdog left running across `jump_to_app` would reset applications
/// that do not feed it. Applications that want watchdog supervision start
/// it themselves; `feed()` then becomes a live tickle by flipping
/// `started` at that future integration point.
pub struct RpWatchdogFeed {
    wd: embassy_rp::watchdog::Watchdog,
    started: bool,
}

impl WatchdogFeed for RpWatchdogFeed {
    fn feed(&mut self) {
        if self.started {
            self.wd.feed(Duration::from_millis(8000));
        }
    }
}

/// `PinDriver` over embassy-rp GPIO (`AnyPin::steal` + `Output`/`Input`).
///
/// Port mapping: `'A'` = GPIO bank 0 (GPIO0..=29), `'B'` = bank 1
/// (GPIO32.., RP2350 only). Output tokens are intentionally leaked
/// (`core::mem::forget`): embassy-rp `Flex`/`Output` drop disconnects the
/// pad (funcsel = NULL), which would silently undo the safe state.
pub struct RpPinDriver;

impl PinDriver for RpPinDriver {
    fn configure(&mut self, port: char, pin: u8, mode: PinMode) {
        let pin_bank: u8 = match port {
            'A' if pin <= 29 => pin,
            'B' if pin <= 15 && cfg!(target_feature = "mclass") => 128 + pin,
            _ => return,
        };
        // SAFETY: single-threaded platform init; each configured pin is
        // stolen exactly once here and the token is leaked below so the
        // configured pad state persists for the whole boot window.
        let any: Peri<'static, AnyPin> = unsafe { AnyPin::steal(pin_bank) };
        match mode {
            PinMode::OutputLow => {
                core::mem::forget(Output::new(any, Level::Low));
            }
            PinMode::OutputHigh => {
                core::mem::forget(Output::new(any, Level::High));
            }
            PinMode::InputPullUp => {
                core::mem::forget(Input::new(any, Pull::Up));
            }
            PinMode::InputPullDown => {
                core::mem::forget(Input::new(any, Pull::Down));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// BootPlatform
// ---------------------------------------------------------------------------

type RpBridge<Fut> = EmbassyUsbBridge<'static, Driver<'static, USB>, Fut>;

/// RP2350 `BootPlatform`: QSPI app/commit regions, USB CDC transport,
/// embassy-time tick, unstarted watchdog feed, Cortex-M arch.
pub struct RpPlatform<Fut: Future + 'static> {
    app: RpFlashRegion,
    commit: RpFlashRegion,
    transport: UsbCdcTransport<RpBridge<Fut>>,
    watchdog: RpWatchdogFeed,
    timer: RpTickTimer,
    uid: [u8; 12],
    legacy_cookie: Option<usize>,
}

impl<Fut: Future + 'static> BootPlatform for RpPlatform<Fut> {
    type Flash = RpFlashRegion;
    type CommitFlash = RpFlashRegion;
    type Transport = UsbCdcTransport<RpBridge<Fut>>;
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
            mcu_type: b"rp2350",
            software_version: b"dev",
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
        // No watchdog scratch decoding (watchdog is never started here);
        // power-on is the conservative classification.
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
        (self.app, self.commit, self.transport, self.watchdog, self.timer)
    }
}

fn flash_read_u32(addr: u32) -> u32 {
    let nocache = XIP_NOCACHE_BASE + (addr - FLASH_BASE as u32);
    // SAFETY: `addr` is the fixed bootloader vector word at `BOOTLOADER_XIP`
    // read through the uncached alias; always a valid flash address.
    unsafe { core::ptr::read_volatile(nocache as *const u32) }
}

/// Build the platform and run the unified bootloader state machine.
///
/// Preserved semantics vs the pre-migration loop: cookie-recovery entry
/// (legacy cookie at the initial-SP-derived mailbox, checked by
/// `BootRunner` via `legacy_cookie_addr`) and the 5 s boot window. Behavior
/// change, by design of the unified runner: a valid committed app now also
/// waits out the boot window (or host activity) instead of jumping
/// instantly with no USB init; invalid/no-commit still parks in recovery.
pub fn run() -> ! {
    // Cookie mailbox derived from our own initial SP word (pre-init XIP read).
    let initial_sp = flash_read_u32(BOOTLOADER_XIP);
    let mailbox = mailbox_from_initial_sp(initial_sp);

    // USB requires a precise 48 MHz clock; the ROSC default is not accurate
    // enough for enumeration, so use the 12 MHz crystal (Pico 2 class boards).
    let mut hal_config = embassy_rp::config::Config::default();
    hal_config.clocks.rosc = None;
    let p = embassy_rp::init(hal_config);

    // Safe pins first: before the transport listener starts (BootPlatform
    // init contract; list is empty until board cfg generation supplies pins).
    apply_safe_pins(INITIAL_SAFE_PINS, &mut RpPinDriver);

    let driver = Driver::new(p.USB, Irqs);
    let mut config = embassy_usb::Config::new(0x1d50, 0x6177);
    config.manufacturer = Some("BareBoot");
    config.product = Some("BareBoot RP2350");
    config.serial_number = Some("0001");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 1024]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 256]> = StaticCell::new();
    static CDC_STATE: StaticCell<CdcAcmState> = StaticCell::new();
    static USB_DEVICE: StaticCell<UsbDevice<'static, Driver<'static, USB>>> = StaticCell::new();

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

    // CHIPID0..3 are the first raw OTP rows on RP2350.
    let mut uid = [0u8; 12];
    let otp_base = OTP_DATA_RAW_BASE as usize;
    for (i, byte) in uid.iter_mut().enumerate() {
        // SAFETY: fixed OTP row window (first 12 bytes), valid on RP2350.
        *byte = unsafe { core::ptr::read_volatile((otp_base + i) as *const u8) };
    }

    let flash = Flash::<_, Blocking, FLASH_SIZE>::new_blocking(p.FLASH);
    // `run()` never returns, so this stack cell outlives every region view.
    let shared = UnsafeCell::new(flash);
    let shared_ptr = &shared as *const UnsafeCell<Flash<'static, FLASH, Blocking, FLASH_SIZE>> as *mut UnsafeCell<Flash<'static, FLASH, Blocking, FLASH_SIZE>>;

    let platform = RpPlatform {
        app: RpFlashRegion::new(shared_ptr, APP_BASE, APP_END),
        commit: RpFlashRegion::new(
            shared_ptr,
            COMMIT_STATE_XIP,
            COMMIT_STATE_XIP + COMMIT_SIZE as u32,
        ),
        transport: UsbCdcTransport::new(bridge, 50),
        watchdog: RpWatchdogFeed {
            wd: embassy_rp::watchdog::Watchdog::new(p.WATCHDOG),
            started: false,
        },
        timer: RpTickTimer::new(),
        uid,
        legacy_cookie: mailbox,
    };
    let mut runner = bareboot_core::BootRunner::<RpPlatform<_>, PAGE_SIZE, COMMIT_SIZE, COMMIT_ALIGN>::new(platform);
    runner.run()
}

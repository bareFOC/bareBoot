//! nRF52840-USB `BootPlatform` wiring.
//!
//! Migrates the nRF52840 USB target onto the hardware-agnostic
//! `bareboot-core` traits: `FlashRegion` pair (application + commit journal)
//! over `NorFlashRegion` wrapping the embassy-nrf NVMC `NorFlash` impl
//! (4096-byte pages, 4-byte word programming), the generic `UsbCdcTransport`
//! from `bareboot-framing` over a synchronous bridge to embassy-usb CDC-ACM
//! on the embassy-nrf USBD driver, an `embassy_time` tick (RTC1 driver
//! installed by `embassy_nrf::init`), an unstarted-watchdog feed hook, and a
//! register-level `PinDriver`, composed into a `BootPlatform` that
//! `BootRunner` drives.
//!
//! Boot decision: GPREGRET (`0xB0`) primary handoff (cleared here before it
//! can re-trigger), universal SRAM mailbox (RAM_END-32) and legacy cookie
//! (RAM_END-8) fallbacks — see `crate::boot`.
//!
//! Code-only verification: no nRF hardware was available when this target was
//! introduced; on-hardware bring-up is pending.
//!
//! References upstream: `bareBoot/targets/rp2350-usb/src/platform.rs`
//! (synchronous embassy-usb bridge pattern), `bareBoot/targets/py32f072/src/platform.rs`
//! (structure mirrored), `bareBoot/crates/bareboot-framing/src/lib.rs`
//! (`UsbCdcTransport`), `openspec/changes/add-nordic-nrf52840-support/design.md` §1.

#![cfg(target_arch = "arm")]

use crate::boot::{
    gpregret_requests_bootloader, APP_BASE, APP_END, COMMIT_BASE, COMMIT_SIZE, FLASH_BASE,
    FLASH_PAGE_SIZE, GPREGRET_ADDR, GUARD_ADDR, LEGACY_COOKIE_ADDR, MAILBOX_ADDR, RAM_BASE,
    RAM_END,
};
use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{
    apply_safe_pins, BootConfig, BootPlatform, CoreError, FlashRegion, NorFlashRegion,
    PinDriver, PinMode, ResetReason, SafePin, TickTimer, WatchdogFeed,
};
use bareboot_framing::{UsbCdcDevice, UsbCdcTransport};
use core::future::Future;
use core::ptr::{read_volatile, write_volatile};
use core::task::{Context, Poll, Waker};
use embassy_nrf::bind_interrupts;
use embassy_nrf::nvmc::Nvmc;
use embassy_nrf::peripherals;
use embassy_nrf::usb::vbus_detect::HardwareVbusDetect;
use embassy_nrf::usb::Driver;
use embassy_time::{Duration, Instant};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State as CdcAcmState};
use embassy_usb::{Builder, UsbDevice};
use static_cell::StaticCell;

const BLOCK_SIZE: usize = 64;
const BOOT_WINDOW_MS: u32 = 3000;
const USB_MTU: usize = 64;
/// USBD peripheral base (ENABLE register for disconnect on jump).
const USBD_BASE: u32 = 0x4000_6000;

/// Initial safe pins applied at platform init via [`apply_safe_pins`].
///
/// Empty: board-specific safe-pin lists are synthesized from cfg at
/// generation time on other targets; [`NrfPinDriver`] is fully functional so
/// populating this list is the only step needed.
pub static INITIAL_SAFE_PINS: &[SafePin] = &[];

// ---------------------------------------------------------------------------
// Flash: NorFlashRegion over embassy NVMC, with 4-byte pad writes
// ---------------------------------------------------------------------------

/// `FlashRegion` over the embassy-nrf NVMC driver.
///
/// `NorFlashRegion` requires word-aligned writes; the BareBoot writer may
/// present a short final chunk, so the tail word is padded with `0xFF`
/// (NOR identity: erased bits stay erased).
pub struct NrfFlashRegion {
    inner: NorFlashRegion<Nvmc<'static>>,
}

impl NrfFlashRegion {
    pub fn new(nvmc: Nvmc<'static>, region_base: u32, region_end: u32) -> Self {
        Self {
            inner: NorFlashRegion::new(nvmc, FLASH_BASE, region_base, region_end),
        }
    }
}

impl FlashRegion for NrfFlashRegion {
    fn page_size(&self) -> usize {
        self.inner.page_size()
    }
    fn region_base(&self) -> u32 {
        self.inner.region_base()
    }
    fn region_end(&self) -> u32 {
        self.inner.region_end()
    }
    fn erase_page(&mut self, addr: u32) -> Result<(), CoreError> {
        self.inner.erase_page(addr)
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        if (addr & 3) != 0 {
            return Err(CoreError::InvalidAddress);
        }
        let full = data.len() & !3;
        if full > 0 {
            self.inner.write_bytes(addr, &data[..full])?;
        }
        if full < data.len() {
            let mut word = [0xFFu8; 4];
            word[..data.len() - full].copy_from_slice(&data[full..]);
            self.inner.write_bytes(addr + full as u32, &word)?;
        }
        Ok(())
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        self.inner.read_bytes(addr, out)
    }
}

// ---------------------------------------------------------------------------
// embassy-usb CDC-ACM -> synchronous `UsbCdcDevice` bridge
// ---------------------------------------------------------------------------

bind_interrupts!(struct Irqs {
    USBD => embassy_nrf::usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => embassy_nrf::usb::vbus_detect::InterruptHandler;
});

/// Synchronous bridge from embassy-usb CDC-ACM to the `UsbCdcDevice` trait.
///
/// The `UsbDevice::run()` future is created exactly once and stored
/// pinned-by-construction in the bridge (embassy-usb documents that
/// dropping/recreating the run future can leave the bus in an invalid
/// state; it is never dropped here — after `prepare_for_jump` the image is
/// replaced by the application). Every `poll()`/`read()`/`write()` call
/// polls the runner future once with a no-op waker, exactly the progress an
/// executor would make, driven from `BootRunner`'s synchronous loop. The
/// endpoint `read_packet`/`write_packet` futures are likewise created fresh
/// and polled once per call (drop-safe on the nRF USBD endpoints before
/// completion — they only touch endpoint registers in the completing poll),
/// matching `UsbCdcTransport`'s retry contract.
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
    /// `UsbDevice::run()` future (caller passes `usb.run()` directly so the
    /// opaque future type is inferred; the `UsbDevice` must outlive it).
    pub fn new(class: CdcAcmClass<'d, D>, runner: Fut) -> Self {
        EmbassyUsbBridge { class, runner }
    }

    fn poll_runner(&mut self) {
        // SAFETY (pinning invariant): the bridge is fully assembled — every
        // move into `UsbCdcTransport`/`NrfUsbPlatform`/`BootRunner`
        // completes inside `BootRunner::new`, before the first poll — and
        // the runner owns it at a fixed stack address for the rest of the
        // boot. The opaque `run()` future is never moved after its first
        // poll, and never dropped before the jump replaces the image.
        let _ = unsafe { core::pin::Pin::new_unchecked(&mut self.runner) }
            .poll(&mut Context::from_waker(Waker::noop()));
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
        // SAFETY: fresh local future polled in place; not moved while pinned
        // and dropped at the end of the call (see type docs).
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
        // SAFETY: fresh local future polled in place; not moved while pinned
        // and dropped at the end of the call (see type docs).
        match unsafe { core::pin::Pin::new_unchecked(&mut fut) }.poll(&mut Context::from_waker(waker)) {
            Poll::Ready(Ok(())) => n,
            _ => 0,
        }
    }

    fn disconnect(&mut self) {
        for _ in 0..16 {
            self.poll_runner();
        }
        // Disable the USBD peripheral so the host does not see a phantom
        // device after the jump (USBD.ENABLE = 0 at base + 0x500).
        // SAFETY: fixed USBD register; single-threaded synchronous context
        // at jump time, interrupts already cleared by jump ordering.
        unsafe {
            write_volatile((USBD_BASE + 0x500) as *mut u32, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Tick / watchdog / safe pins / GPREGRET
// ---------------------------------------------------------------------------

/// 1 ms tick over `embassy_time::Instant` (RTC1 driver from `embassy_nrf::init`).
pub struct EmbassyTickTimer {
    next: Instant,
}

impl EmbassyTickTimer {
    pub fn new() -> Self {
        Self {
            next: Instant::now() + Duration::from_millis(1),
        }
    }
}

impl TickTimer for EmbassyTickTimer {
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
/// hardware watchdog: a watchdog left running across `jump_to_app` would
/// reset applications that do not feed it (RP2350 target precedent).
/// Applications that want supervision start the WDT themselves.
pub struct NrfWatchdogFeed {
    #[allow(dead_code)]
    started: bool,
}

impl WatchdogFeed for NrfWatchdogFeed {
    fn feed(&mut self) {
        // Intentionally unstarted in the bootloader (see type docs).
    }
}

/// `PinDriver` over raw nRF GPIO registers. Port mapping: `'0'` = P0
/// (`0x5000_0000`), `'1'` = P1 (`0x5000_0300`).
pub struct NrfPinDriver;

impl PinDriver for NrfPinDriver {
    fn configure(&mut self, port: char, pin: u8, mode: PinMode) {
        let base: u32 = match (port, pin) {
            ('0', 0..=31) => 0x5000_0000,
            ('1', 0..=15) => 0x5000_0300,
            _ => return,
        };
        let cnf_addr = base + 0x700 + 4 * pin as u32;
        let mask = 1u32 << pin;
        // SAFETY: GPIO port blocks are mapped peripheral space; only the
        // requested pin's PIN_CNF field and OUTSET/OUTCLR bits are touched.
        unsafe {
            let cnf = match mode {
                PinMode::OutputLow | PinMode::OutputHigh => 0x03u32, // DIR=out, INPUT=disconnect
                PinMode::InputPullUp => 0x0C,                        // DIR=in, INPUT=connect, PULL=up(3)
                PinMode::InputPullDown => 0x04,                      // DIR=in, INPUT=connect, PULL=down(1)
            };
            write_volatile(cnf_addr as *mut u32, cnf);
            match mode {
                PinMode::OutputLow => write_volatile((base + 0x50C) as *mut u32, mask),
                PinMode::OutputHigh => write_volatile((base + 0x508) as *mut u32, mask),
                _ => {}
            }
        }
    }
}

/// Read the retained GPREGRET byte.
fn read_gpregret() -> u8 {
    // SAFETY: POWER->GPREGRET is a mapped peripheral byte register.
    unsafe { read_volatile(GPREGRET_ADDR as *const u8) }
}

/// Clear GPREGRET so the handoff cannot re-trigger after the jump.
fn clear_gpregret() {
    // SAFETY: POWER->GPREGRET is a mapped peripheral byte register.
    unsafe { write_volatile(GPREGRET_ADDR as *mut u8, 0) }
}

// ---------------------------------------------------------------------------
// BootPlatform
// ---------------------------------------------------------------------------

type NrfUsbDriver = Driver<'static, peripherals::USBD, HardwareVbusDetect>;
type NrfUsbBridge<Fut> = EmbassyUsbBridge<'static, NrfUsbDriver, Fut>;

/// nRF52840-USB `BootPlatform`: NVMC app/commit regions, USB CDC transport,
/// embassy-time tick, unstarted watchdog, Cortex-M arch.
pub struct NrfUsbPlatform<Fut: Future + 'static> {
    app: NrfFlashRegion,
    commit: NrfFlashRegion,
    transport: UsbCdcTransport<NrfUsbBridge<Fut>>,
    watchdog: NrfWatchdogFeed,
    timer: EmbassyTickTimer,
    uid: [u8; 12],
}

impl<Fut: Future + 'static> BootPlatform for NrfUsbPlatform<Fut> {
    type Flash = NrfFlashRegion;
    type CommitFlash = NrfFlashRegion;
    type Transport = UsbCdcTransport<NrfUsbBridge<Fut>>;
    type Watchdog = NrfWatchdogFeed;
    type Timer = EmbassyTickTimer;
    type Arch = CortexMArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 0x0001_0100,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_BASE,
            block_size: BLOCK_SIZE,
            mcu_type: b"nrf52840",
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

    fn mailbox_addr(&self) -> Option<u32> {
        Some(MAILBOX_ADDR)
    }

    fn legacy_cookie_addr(&self) -> Option<u32> {
        Some(LEGACY_COOKIE_ADDR)
    }

    fn boot_loop_guard_addr(&self) -> Option<usize> {
        Some(GUARD_ADDR as usize)
    }

    fn reset_reason(&self) -> ResetReason {
        ResetReason::PowerOn
    }

    fn read_mailbox_request(&mut self) -> bool {
        // Primary: GPREGRET handoff (checked + cleared first so a stale flag
        // can never trap a healthy app after we jump).
        let gpregret = read_gpregret();
        let gpregret_req = gpregret_requests_bootloader(gpregret);
        if gpregret_req {
            clear_gpregret();
        }
        // Secondary: universal mailbox (RAM_END-32, SoftResetMailbox form).
        let mb_req = {
            let ptr = MAILBOX_ADDR as *mut bareboot_protocol::SoftResetMailbox;
            // SAFETY: MAILBOX_ADDR is the aligned SRAM mailbox slot in `boot`.
            let mb = unsafe { read_volatile(ptr) };
            if mb.is_valid() && mb.magic == bareboot_protocol::REQUEST_BOOTLOADER {
                // SAFETY: clearing the 8-byte magic header at MAILBOX_ADDR.
                unsafe { write_volatile(MAILBOX_ADDR as *mut u64, 0) };
                true
            } else {
                false
            }
        };
        // Tertiary: guard slot + legacy top-of-SRAM cookie (u64 token form).
        let guard_req = bareboot_core::check_and_clear_bootloader_request(GUARD_ADDR as usize);
        let legacy_req =
            bareboot_core::check_and_clear_bootloader_request(LEGACY_COOKIE_ADDR as usize);
        gpregret_req || mb_req || guard_req || legacy_req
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

/// Build the platform and run the unified bootloader state machine.
pub fn run() -> ! {
    // USB requires a precise 48 MHz clock derived from the 64 MHz HFCLK;
    // the internal RC oscillator is not accurate enough for enumeration, so
    // use the external 32 MHz crystal fitted on nRF52840 modules.
    let mut hal_config = embassy_nrf::config::Config::default();
    hal_config.hfclk_source = embassy_nrf::config::HfclkSource::ExternalXtal;
    let p = embassy_nrf::init(hal_config);

    // Safe pins first (list empty until board cfg generation supplies pins).
    apply_safe_pins(INITIAL_SAFE_PINS, &mut NrfPinDriver);

    let driver = Driver::new(p.USBD, Irqs, HardwareVbusDetect::new(Irqs));
    let mut config = embassy_usb::Config::new(0x1d50, 0x6177);
    config.manufacturer = Some("BareBoot");
    config.product = Some("BareBoot nRF52840");
    config.serial_number = Some("0001");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 1024]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 256]> = StaticCell::new();
    static CDC_STATE: StaticCell<CdcAcmState> = StaticCell::new();
    static USB_DEVICE: StaticCell<UsbDevice<'static, NrfUsbDriver>> = StaticCell::new();

    let config_desc = CONFIG_DESC.init([0; 1024]);
    let bos_desc = BOS_DESC.init([0; 256]);
    let control_buf = CONTROL_BUF.init([0; 256]);
    let cdc_state = CDC_STATE.init(CdcAcmState::new());

    let mut builder = Builder::new(driver, config, config_desc, bos_desc, &mut [], control_buf);
    let class = CdcAcmClass::new(&mut builder, cdc_state, USB_MTU as u16);
    let usb: &'static mut UsbDevice<'static, NrfUsbDriver> = USB_DEVICE.init(builder.build());
    let bridge = EmbassyUsbBridge::new(class, usb.run());

    // FICR DEVICEID (8 bytes) zero-padded to the 12-byte UID contract.
    let mut uid = [0u8; 12];
    // SAFETY: FICR DEVICEID at 0x1000_0060 is read-only factory ID space.
    unsafe {
        for i in 0..8 {
            uid[i] = read_volatile((0x1000_0060 + i) as *const u8);
        }
    }

    // Two stateless NVMC register handles (app + commit regions). The token
    // clone is sound here: construction is single-threaded and both regions
    // are only ever used sequentially by the synchronous BootRunner loop.
    // SAFETY: see above — `clone_unchecked` duplicates the NVMC peripheral
    // token for a second stateless register wrapper; no concurrent access.
    let nvmc_b_token = unsafe { p.NVMC.clone_unchecked() };
    let nvmc_a = Nvmc::new(p.NVMC);
    let nvmc_b = Nvmc::new(nvmc_b_token);

    let platform = NrfUsbPlatform {
        app: NrfFlashRegion::new(nvmc_a, APP_BASE, APP_END),
        commit: NrfFlashRegion::new(nvmc_b, COMMIT_BASE, COMMIT_BASE + COMMIT_SIZE as u32),
        transport: UsbCdcTransport::new(bridge, 50),
        watchdog: NrfWatchdogFeed { started: false },
        timer: EmbassyTickTimer::new(),
        uid,
    };
    let mut runner =
        bareboot_core::BootRunner::<NrfUsbPlatform<_>, { FLASH_PAGE_SIZE }, { COMMIT_SIZE }, 16>::new(
            platform,
        );
    runner.run()
}

//! CH32V203 `BootPlatform` wiring (sync USB reference target #4, RISC-V).
//!
//! Migrates the CH32V203 target onto `BootPlatform` + `BootRunner` +
//! `bareboot_arch_riscv::RiscvArch` + `PinDriver`, bridging ch32-hal's
//! embassy-usb OTG-FS driver to the sync `UsbCdcDevice` trait behind
//! `UsbCdcTransport`. The flash register sequences are preserved from the
//! pre-migration target (now bounds-checked `FlashRegion`s, odd-length
//! writes handled); the commit journal is the core
//! `MonotonicCommitJournal` in its own 4 KiB sector before the app
//! (unified boot|commit|app|reserve layout — see `crate` docs).
//!
//! Measured fit: the pre-migration binary was 20,450 B of text; the
//! migrated USB image measures 25,582 B (text+data), so the 4 KiB slot
//! assumed by earlier documents is infeasible for the embassy-usb stack
//! and the boot slot is 28 KiB (`BOOT_SIZE`, link-enforced by
//! `memory.x`; the UART-multibus variant measures 16,056 B).
//! Code-only verification in this change (no hardware on the bench):
//! cross-compile for `riscv32imc-unknown-none-elf`.
//!
//! References upstream: `bareBoot/targets/ch32v203-usb/src/main.rs`
//! (pre-migration register sequences), `bareBoot/crates/bareboot-core/src/hal.rs`,
//! `bareBoot/crates/bareboot-arch-riscv/src/lib.rs`,
//! `bareBoot/targets/py32f072/src/platform.rs` (structure mirrored).

#![cfg(target_arch = "riscv32")]

use crate::{
    APP_BASE, APP_END, COMMIT_BASE, COMMIT_SIZE, FLASH_PAGE_SIZE, GUARD_ADDR, MAILBOX_ADDR,
    RAM_BASE, RAM_END,
};
use bareboot_arch_riscv::RiscvArch;
use bareboot_core::{
    apply_safe_pins, BootConfig, BootPlatform, BusTransport, CoreError, FlashRegion, PinDriver,
    PinMode, ResetReason, SafePin, TickTimer, WatchdogFeed,
};
use bareboot_framing::{UsbCdcDevice, UsbCdcTransport};
use core::future::Future;
use core::task::{Context, Poll, Waker};
use embassy_time::{Duration, Instant};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State as CdcAcmState};
use embassy_usb::{Builder, UsbDevice};

const BLOCK_SIZE: usize = 64;
const BOOT_WINDOW_MS: u32 = 5000;
const USB_MTU: usize = 64;

// Flash controller (FPEC) registers, CH32V20x: base 0x40022000.
const FPEC_KEYR: *mut u32 = 0x4002_2004 as *mut u32;
const FPEC_SR: *const u32 = 0x4002_200C as *const u32;
const FPEC_CR: *mut u32 = 0x4002_2010 as *mut u32;
const FPEC_AR: *mut u32 = 0x4002_2014 as *mut u32;
const FPEC_SR_BSY: u32 = 1 << 0;
const FPEC_CR_PG: u32 = 1 << 0;
const FPEC_CR_PER: u32 = 1 << 1;
const FPEC_CR_STRT: u32 = 1 << 6;

/// Initial safe pins applied at platform init via [`apply_safe_pins`].
///
/// Empty: board-specific `initial_pins` lists are synthesized from
/// `bareboot.cfg` at generation time (a non-goal of the unification
/// change); [`Ch32PinDriver`] is fully functional so populating this list
/// is the only step needed when a board definition supplies pins.
pub static INITIAL_SAFE_PINS: &[SafePin] = &[];

// ---------------------------------------------------------------------------
// Flash: register-poke `FlashRegion` views (app page + commit sector)
// ---------------------------------------------------------------------------

/// Bounds-checked `FlashRegion` over the CH32V203 FPEC register block.
///
/// `erase_span` is the byte span one `erase_page` call must clear: the
/// 256 B hardware page for the app region, and the whole 4 KiB journal
/// sector for the commit region (the core journal erases its sector).
pub struct Ch32FlashRegion {
    base: u32,
    end: u32,
    erase_span: usize,
}

impl Ch32FlashRegion {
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

    /// Erase one 256 B hardware page at `addr`.
    fn erase_hw_page(addr: u32) {
        // SAFETY: FPEC sequence (unlock keys, PER+STRT, BSY wait) preserved
        // from the pre-migration target; `addr` is bounds-checked by the
        // caller to lie inside the region being erased.
        unsafe {
            core::ptr::write_volatile(FPEC_KEYR, 0x4567_0123);
            core::ptr::write_volatile(FPEC_KEYR, 0xCDEF_89AB);
            core::ptr::write_volatile(FPEC_CR, FPEC_CR_PER);
            core::ptr::write_volatile(FPEC_AR, addr);
            core::ptr::write_volatile(FPEC_CR, FPEC_CR_PER | FPEC_CR_STRT);
            while core::ptr::read_volatile(FPEC_SR) & FPEC_SR_BSY != 0 {}
            core::ptr::write_volatile(FPEC_CR, 0);
        }
    }
}

impl FlashRegion for Ch32FlashRegion {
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
            Self::erase_hw_page(addr + off as u32);
            off += FLASH_PAGE_SIZE;
        }
        Ok(())
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        self.check(addr, data.len())?;
        // SAFETY: halfword programming sequence (unlock, PG per halfword,
        // BSY wait) preserved from the pre-migration target; the address
        // window is bounds-checked above and the odd tail byte is padded
        // with 0xFF (NOR-identity: erased bits stay erased).
        unsafe {
            core::ptr::write_volatile(FPEC_KEYR, 0x4567_0123);
            core::ptr::write_volatile(FPEC_KEYR, 0xCDEF_89AB);
            for (i, pair) in data.chunks(2).enumerate() {
                let mut bytes = [0xFFu8; 2];
                bytes[..pair.len()].copy_from_slice(pair);
                let word = u16::from_le_bytes(bytes);
                core::ptr::write_volatile(FPEC_CR, FPEC_CR_PG);
                core::ptr::write_volatile((addr + (i * 2) as u32) as *mut u16, word);
                while core::ptr::read_volatile(FPEC_SR) & FPEC_SR_BSY != 0 {}
                core::ptr::write_volatile(FPEC_CR, 0);
            }
        }
        Ok(())
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        self.check(addr, out.len())?;
        for (i, b) in out.iter_mut().enumerate() {
            // SAFETY: bounds-checked flash window above; CH32 flash reads
            // are direct-mapped loads through the FPEC window.
            *b = unsafe { core::ptr::read_volatile((addr + i as u32) as *const u8) };
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ch32-hal USB OTG-FS -> synchronous `UsbCdcDevice` bridge
// ---------------------------------------------------------------------------

/// Synchronous bridge from ch32-hal's embassy-usb OTG-FS driver to
/// `UsbCdcDevice`. Same architecture as the RP bridge (the one-and-only
/// `UsbDevice::run()` future is stored and polled manually with a no-op
/// waker from `BootRunner`'s loop; see the RP2350 platform docs for the
/// pinning invariant), with one difference: the CH32 OTG endpoint queues
/// the packet into endpoint registers *before* its write future pends, so
/// a dropped-then-retried write could duplicate bytes. `write()` therefore
/// polls the same future (interleaved with runner polls) until it resolves
/// or a large spin budget expires, instead of returning `Pending` as 0.
pub struct Ch32UsbBridge<'d, D, Fut>
where
    D: embassy_usb::driver::Driver<'d>,
    Fut: Future + 'd,
{
    class: CdcAcmClass<'d, D>,
    runner: Fut,
}

impl<'d, D, Fut> Ch32UsbBridge<'d, D, Fut>
where
    D: embassy_usb::driver::Driver<'d>,
    Fut: Future + 'd,
{
    /// Create the bridge, taking ownership of the one-and-only
    /// `UsbDevice::run()` future (caller passes `usb.run()` directly so
    /// the opaque type is inferred; the `UsbDevice` must outlive it).
    pub fn new(class: CdcAcmClass<'d, D>, runner: Fut) -> Self {
        Self { class, runner }
    }

    fn poll_runner(&mut self) {
        // SAFETY (pinning invariant): identical to the RP2350 bridge — all
        // moves complete inside `BootRunner::new` before the first poll;
        // the runner owns the bridge at a fixed stack address afterwards,
        // and the run future is never dropped before the jump.
        let _ = unsafe { core::pin::Pin::new_unchecked(&mut self.runner) }
            .poll(&mut Context::from_waker(Waker::noop()));
    }
}

impl<'d, D, Fut> UsbCdcDevice for Ch32UsbBridge<'d, D, Fut>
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
        // SAFETY: fresh local future polled in place (see bridge docs);
        // the CH32 read future arms RX ACK before pending, which is
        // idempotent across retries.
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
        let n = buf.len().min(USB_MTU);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = self.class.write_packet(&buf[..n]);
        // SAFETY: `fut` is a fresh local polled in place until resolution;
        // it is not moved while pinned (see bridge docs for why this
        // driver must not be dropped mid-write).
        let mut pinned = unsafe { core::pin::Pin::new_unchecked(&mut fut) };
        for _ in 0..500_000u32 {
            // Disjoint-field borrow: `fut` holds `self.class`, this polls
            // only `self.runner` — the endpoint and device state machines
            // both advance on every iteration.
            let _ = unsafe { core::pin::Pin::new_unchecked(&mut self.runner) }.poll(&mut cx);
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(())) => return n,
                Poll::Ready(Err(_)) => return 0,
                Poll::Pending => {}
            }
        }
        // Host stopped reading mid-transfer: the packet is already queued
        // in the endpoint registers; reporting 0 lets the transport retry
        // on a later tick (possible duplicate only in this wedged-host
        // case — the session cannot complete until the host reads).
        0
    }

    fn disconnect(&mut self) {
        for _ in 0..16 {
            self.poll_runner();
        }
        // CH32V203 USBD has no pull-up teardown equivalent used by the
        // pre-migration target; dropping the state machine (never polling
        // `run()` again after `prepare_for_jump`) plus the PFIC mask in
        // `RiscvArch::jump_to_app` is the whole cleandown.
    }
}

// ---------------------------------------------------------------------------
// Tick timer / watchdog / safe pins
// ---------------------------------------------------------------------------

/// 1 ms tick over `embassy_time::Instant` (ch32-hal time driver via its
/// `embassy` feature, as linked by the pre-migration target).
pub struct Ch32TickTimer {
    next: Instant,
}

impl Ch32TickTimer {
    pub fn new() -> Self {
        Self {
            next: Instant::now() + Duration::from_millis(1),
        }
    }
}

impl TickTimer for Ch32TickTimer {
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

/// Watchdog feed hook (IWDG KR register). Deliberately never started by
/// the bootloader — same rationale as the RP targets: a watchdog left
/// running across the jump would reset applications that do not feed it.
pub struct Ch32WatchdogFeed {
    started: bool,
}

impl WatchdogFeed for Ch32WatchdogFeed {
    fn feed(&mut self) {
        if self.started {
            // SAFETY: IWDG_KR (0x40003000) reload key 0xAAAA refreshes the
            // counter; fixed mapped register, refresh-only write.
            unsafe { core::ptr::write_volatile(0x4000_3000 as *mut u32, 0xAAAA) };
        }
    }
}

/// `PinDriver` over CH32V203 GPIO registers (CRL/CRH + BSRR).
///
/// Port mapping: `'A'..'D'` -> GPIOA..GPIOD, pin 0..=15. The port clock is
/// enabled in RCC_APB2PCENR before the pad is touched.
pub struct Ch32PinDriver;

impl PinDriver for Ch32PinDriver {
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
        // SAFETY: fixed RCC/GPIO register windows for the CH32V20x family;
        // CRL covers pins 0..=7, CRH pins 8..=15, 4 bits per pin. The clock
        // enable precedes any pad access.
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
                // Output push-pull 2 MHz (MODE=10b, CNF=00b) — safe default drive.
                PinMode::OutputLow | PinMode::OutputHigh => 0b0010 << shift,
                // Input with pull-up/down (MODE=00b, CNF=10b; ODR selects).
                PinMode::InputPullUp | PinMode::InputPullDown => 0b1000 << shift,
            };
            let cur = core::ptr::read_volatile(cfg_reg);
            core::ptr::write_volatile(cfg_reg, (cur & !mask) | cfg_bits);
            match mode {
                PinMode::OutputLow => {
                    core::ptr::write_volatile((gpio_base + 0x10) as *mut u32, 1u32 << (pin + 16));
                }
                PinMode::OutputHigh => {
                    core::ptr::write_volatile((gpio_base + 0x10) as *mut u32, 1u32 << pin);
                }
                PinMode::InputPullUp => {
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

/// CH32V203 `BootPlatform`: FPEC app/commit regions, a `BusTransport`
/// (USB CDC by default, UART Multibus under feature `uart-multibus`),
/// embassy-time tick, unstarted IWDG feed hook, RISC-V arch.
pub struct Ch32Platform<T> {
    pub transport: T,
    pub uid: [u8; 12],
    pub software_version: &'static [u8],
}

impl<T: BusTransport> BootPlatform for Ch32Platform<T> {
    type Flash = Ch32FlashRegion;
    type CommitFlash = Ch32FlashRegion;
    type Transport = T;
    type Watchdog = Ch32WatchdogFeed;
    type Timer = Ch32TickTimer;
    type Arch = RiscvArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 0x0001_0100,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_BASE,
            block_size: BLOCK_SIZE,
            mcu_type: b"ch32v203c8",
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
            Ch32FlashRegion::app(),
            Ch32FlashRegion::commit(),
            self.transport,
            Ch32WatchdogFeed { started: false },
            Ch32TickTimer::new(),
        )
    }
}

ch32_hal::bind_interrupts!(struct Irqs {
    USB_LP_CAN1_RX0 => ch32_hal::usbd::InterruptHandler<ch32_hal::peripherals::USBD>;
});

/// Build the platform and run the unified bootloader state machine.
pub fn run() -> ! {
    let p = ch32_hal::init(ch32_hal::Config {
        rcc: ch32_hal::rcc::Config::SYSCLK_FREQ_144MHZ_HSI,
        ..Default::default()
    });

    // Safe pins first, before the transport listener starts.
    apply_safe_pins(INITIAL_SAFE_PINS, &mut Ch32PinDriver);

    // UART Multibus profile (feature `uart-multibus`): same BootPlatform/
    // BootRunner core, USART1 split-segment transport instead of USB.
    #[cfg(feature = "uart-multibus")]
    {
        let mut muid = [0u8; 12];
        for (i, b) in muid.iter_mut().enumerate() {
            // SAFETY: fixed ESIG UID window 0x1FFF_F7E8 (12 bytes), always mapped.
            *b = unsafe { core::ptr::read_volatile((0x1FFF_F7E8 + i) as *const u8) };
        }
        crate::multibus::run_platform(muid)
    }

    let driver = ch32_hal::usbd::Driver::new(p.USBD, Irqs, p.PA12, p.PA11);
    let mut config = embassy_usb::Config::new(0xc0de, 0xcafe);
    config.product = Some("BareBoot USB");
    config.serial_number = Some("0001");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    // Descriptor buffers + device live in statics: `static_cell` is
    // unavailable here because riscv32imc has no compare-exchange
    // atomics, and the `run()` future stored in the bridge borrows the
    // `UsbDevice` for the whole boot. Single-threaded one-time init:
    // each static is written exactly once below, before any poll.
    static mut CONFIG_DESC: [u8; 256] = [0; 256];
    static mut BOS_DESC: [u8; 256] = [0; 256];
    static mut CONTROL_BUF: [u8; 64] = [0; 64];
    static mut CDC_STATE: CdcAcmState = CdcAcmState::new();
    /// Sync wrapper for the one-time-init device slot (single-core
    /// QingKe, written once before the runner starts — see below).
    struct SyncSlot<T>(core::cell::UnsafeCell<T>);
    // SAFETY: the slot is written exactly once during single-threaded
    // platform init and only accessed through the resulting `&'static mut`
    // afterwards; no other core/thread exists on this target.
    unsafe impl<T> Sync for SyncSlot<T> {}

    static USB_DEVICE: SyncSlot<
        core::mem::MaybeUninit<
            UsbDevice<'static, ch32_hal::usbd::Driver<'static, ch32_hal::peripherals::USBD>>,
        >,
    > = SyncSlot(core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()));

    // SAFETY: one-time initialization on this single core, before the
    // runner (and thus any concurrent access) exists; afterwards the
    // buffers are only read by the device state machine through the
    // `UsbDevice`'s own shared references.
    let (config_desc, bos_desc, control_buf, cdc_state) = unsafe {
        (
            &mut *core::ptr::addr_of_mut!(CONFIG_DESC),
            &mut *core::ptr::addr_of_mut!(BOS_DESC),
            &mut *core::ptr::addr_of_mut!(CONTROL_BUF),
            &mut *core::ptr::addr_of_mut!(CDC_STATE),
        )
    };
    let mut builder = Builder::new(driver, config, config_desc, bos_desc, &mut [], control_buf);
    let class = CdcAcmClass::new(&mut builder, cdc_state, 64);
    let usb: &'static mut UsbDevice<
        'static,
        ch32_hal::usbd::Driver<'static, ch32_hal::peripherals::USBD>,
    > = unsafe {
        let slot = &mut *USB_DEVICE.0.get();
        slot.write(builder.build());
        slot.assume_init_mut()
    };
    let bridge = Ch32UsbBridge::new(class, usb.run());

    let mut uid = [0u8; 12];
    for (i, b) in uid.iter_mut().enumerate() {
        // SAFETY: fixed ESIG UID window 0x1FFF_F7E8 (12 bytes), always mapped.
        *b = unsafe { core::ptr::read_volatile((0x1FFF_F7E8 + i) as *const u8) };
    }

    let platform = Ch32Platform {
        transport: UsbCdcTransport::<_, { bareboot_protocol::MAX_FRAME_BYTES * 2 }>::new(bridge, 50),
        uid,
        software_version: b"dev",
    };
    let mut runner = bareboot_core::BootRunner::<Ch32Platform<_>, FLASH_PAGE_SIZE, { COMMIT_SIZE as usize }, 16>::new(platform);
    runner.run()
}

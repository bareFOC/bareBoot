//! BareBoot STM32G4 platform (STM32G431CB, Cortex-M4F) with a raw-register
//! FDCAN1 host transport.
//!
//! This is a CAN-only platform scaffold: the host transport is
//! [`bareboot_framing::CanBusTransport`] over [`Fdcan1Hw`], which implements
//! [`bareboot_framing::CanHw`] directly against the Bosch M_CAN/FDCAN register
//! block. Classic 8-byte and CAN-FD 64-byte payloads are supported, with
//! optional FD data-phase (BRS) timing.
//!
//! Register references (consulted, not vendored here):
//! - RM0440 Rev 7 (§44 FDCAN, §8 FLASH, §11 GPIO, §9 RCC). FDCAN1 is at
//!   `0x4000_6400`, its message RAM (`FDCANRAM1`) at `0x4000_A400`.
//! - `stm32-metapac` `can_fdcan_v1.rs` / `fdcanram_v1.rs` (offsets/bitfields).
//! - Katapult `src/stm32/fdcan.c` (`ref/katapult`, read-only) for the filter
//!   layout and bit-timing scheme.

#![no_std]

use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{
    apply_safe_pins, check_and_clear_bootloader_request, ArchBoot, BootConfig, BootPlatform,
    BootRunner, BusTransport, CoreError, FlashRegion, PinMode, PollEvent, ResetReason, TickTimer,
    WatchdogFeed,
};
use bareboot_framing::{CanBusTransport, CanHw};
#[cfg(host_uart_multibus)]
use bareboot_core::runner::write_app_handoff_mailbox_uart_multibus;
#[cfg(host_uart_multibus)]
use bareboot_framing::{MultibusNodeState, UartMultibusHal, UartMultibusTransport};
use bareboot_protocol::{SoftResetMailbox, REQUEST_BOOTLOADER};
use core::ptr::{read_volatile, write_volatile};

include!(concat!(env!("OUT_DIR"), "/board_config_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/safe_pins_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/status_led_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/transport_arbiter_generated.rs"));

/// Magic-tagged flash slot holding the per-board static address
/// (`flash_bareboot_swd.py --addr 0xNN`).
///
/// References upstream: `bareBoot/scripts/flash_bareboot_swd.py`,
/// `bareBoot/platforms/stm32h503/src/lib.rs`.
#[repr(C)]
struct BarebootAddressSlot {
    magic: [u8; 8],
    addr: u8,
    reserved: [u8; 3],
}

#[used]
#[unsafe(link_section = ".rodata.bareboot_addr")]
static HOST_STATIC_ADDR_SLOT: BarebootAddressSlot = BarebootAddressSlot {
    magic: *b"BBADDR01",
    addr: HOST_STATIC_ADDR,
    reserved: [0; 3],
};

/// Resolve the active static address: patched flash slot first, then the
/// compile-time `HOST_STATIC_ADDR`, then a silicon-UID fallback.
fn provisioned_static_addr(uid_words: &[u32; 3]) -> u8 {
    // SAFETY: `HOST_STATIC_ADDR_SLOT` is a 12-byte, naturally aligned static
    // mapped into read-only flash for the whole lifetime of the bootloader.
    let patched = unsafe { read_volatile(core::ptr::addr_of!(HOST_STATIC_ADDR_SLOT.addr)) };
    if (0x08..=0x77).contains(&patched) {
        patched
    } else if HOST_STATIC_ADDR != 0 {
        HOST_STATIC_ADDR
    } else {
        bareboot_protocol::fallback_address(uid_words)
    }
}

/// HSI is the reset clock source: SYSCLK = PCLK1 = 16 MHz. The bootloader
/// deliberately leaves the PLL untouched so the application owns clock setup.
const SYSCLK_HZ: u32 = 16_000_000;
const BOOTLOADER_IDLE_TIMEOUT_MS: u32 = 30_000;
const BLOCK_SIZE: usize = 64;

#[cfg(host_uart_multibus)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-uart-multibus-0.1";
#[cfg(all(host_can, not(host_uart_multibus)))]
const SOFTWARE_VERSION: &[u8] = b"bareboot-can-0.1";

// ---------------------------------------------------------------------------
// Core addresses
// ---------------------------------------------------------------------------

const UID_BASE: u32 = 0x1FFF_7590;

const RCC_BASE: u32 = 0x4002_1000;
const RCC_APB1RSTR1: *mut u32 = (RCC_BASE + 0x38) as *mut u32;
const RCC_AHB2ENR: *mut u32 = (RCC_BASE + 0x4C) as *mut u32;
const RCC_APB1ENR1: *mut u32 = (RCC_BASE + 0x58) as *mut u32;
const RCC_APB2ENR: *mut u32 = (RCC_BASE + 0x60) as *mut u32;
const RCC_CCIPR: *mut u32 = (RCC_BASE + 0x88) as *mut u32;
const RCC_CSR: *mut u32 = (RCC_BASE + 0x94) as *mut u32;
const RCC_APB1ENR1_FDCANEN: u32 = 1 << 25;
const RCC_APB2ENR_USART1EN: u32 = 1 << 14;
const RCC_APB1RSTR1_FDCANRST: u32 = 1 << 25;
/// `RCC_CCIPR.FDCANSEL`: 0 = HSE, 1 = PLL1_Q, 2 = PCLK1.
const RCC_CCIPR_FDCANSEL_MASK: u32 = 0x3 << 24;
const RCC_CCIPR_FDCANSEL_PCLK1: u32 = 0x2 << 24;
const RCC_CSR_RMVF: u32 = 1 << 23;
const RCC_CSR_SFTRSTF: u32 = 1 << 28;
const RCC_CSR_IWDGRSTF: u32 = 1 << 29;
const RCC_CSR_WWDGRSTF: u32 = 1 << 30;

const GPIO_BASE: u32 = 0x4800_0000;

const FLASH_BASE: u32 = 0x4002_2000;
const FLASH_KEYR: *mut u32 = (FLASH_BASE + 0x08) as *mut u32;
const FLASH_SR: *mut u32 = (FLASH_BASE + 0x10) as *mut u32;
const FLASH_CR: *mut u32 = (FLASH_BASE + 0x14) as *mut u32;

const IWDG_BASE: u32 = 0x4000_3000;
const IWDG_KR: *mut u32 = IWDG_BASE as *mut u32;
const IWDG_PR: *mut u32 = (IWDG_BASE + 0x04) as *mut u32;
const IWDG_RLR: *mut u32 = (IWDG_BASE + 0x08) as *mut u32;
const IWDG_SR: *const u32 = (IWDG_BASE + 0x0C) as *const u32;

const SYST_CSR: *mut u32 = 0xE000_E010 as *mut u32;
const SYST_RVR: *mut u32 = 0xE000_E014 as *mut u32;
const SYST_CVR: *mut u32 = 0xE000_E018 as *mut u32;

// ---------------------------------------------------------------------------
// FDCAN1 (Bosch M_CAN) register block
// ---------------------------------------------------------------------------

const FDCAN1_BASE: u32 = 0x4000_6400;
/// FDCAN message RAM (`FDCANRAM1`), 0x350 bytes on STM32G431.
const FDCAN_MSG_RAM: u32 = 0x4000_A400;

// Register offsets (RM0440 §44.3, metapac `can_fdcan_v1`).
const FDCAN_DBTP: u32 = FDCAN1_BASE + 0x00C;
const FDCAN_CCCR: u32 = FDCAN1_BASE + 0x018;
const FDCAN_NBTP: u32 = FDCAN1_BASE + 0x01C;
const FDCAN_IE: u32 = FDCAN1_BASE + 0x054;
const FDCAN_ILS: u32 = FDCAN1_BASE + 0x058;
const FDCAN_ILE: u32 = FDCAN1_BASE + 0x05C;
const FDCAN_RXGFC: u32 = FDCAN1_BASE + 0x080;
const FDCAN_RXF0S: u32 = FDCAN1_BASE + 0x090;
const FDCAN_RXF0A: u32 = FDCAN1_BASE + 0x094;
const FDCAN_TXBC: u32 = FDCAN1_BASE + 0x0C0;
const FDCAN_TXFQS: u32 = FDCAN1_BASE + 0x0C4;
const FDCAN_TXBAR: u32 = FDCAN1_BASE + 0x0CC;
const FDCAN_TXBTO: u32 = FDCAN1_BASE + 0x0D4;

// CCCR bits.
const CCCR_INIT: u32 = 1 << 0;
const CCCR_CCE: u32 = 1 << 1;
const CCCR_FDOE: u32 = 1 << 8;
const CCCR_BRSE: u32 = 1 << 9;
const CCCR_PXHD: u32 = 1 << 12;

// TXFQS fields.
const TXFQS_TFQF: u32 = 1 << 21;
const TXFQS_TFQPI_SHIFT: u32 = 16;
const TXFQS_TFQPI_MASK: u32 = 0x3;

// RXF0S fields.
const RXF0S_F0FL_MASK: u32 = 0xF;
const RXF0S_F0GI_SHIFT: u32 = 8;
const RXF0S_F0GI_MASK: u32 = 0x3;

// Message-RAM layout (fixed on FDCAN v1; see RM0440 and metapac
// `fdcanram_v1` / Katapult `struct fdcan_msg_ram`): 28 standard filters,
// 8 extended filters, Rx FIFO 0 (3), Rx FIFO 1 (3), Tx event FIFO (3),
// Tx buffers (3). Each FIFO element is 18 words / 72 bytes.
const MSG_STD_FILTER: u32 = FDCAN_MSG_RAM;
const MSG_RXF0: u32 = FDCAN_MSG_RAM + 0x0B0;
const MSG_TXBUF: u32 = FDCAN_MSG_RAM + 0x278;
const FDCAN_ELEM_WORDS: u32 = 18;
const FDCAN_ELEM_BYTES: u32 = FDCAN_ELEM_WORDS * 4;

// CAN admin / data identifiers (Katapult `canserial.h`).
const CAN_ADMIN_ID: u32 = 0x3F0;

// ---------------------------------------------------------------------------
// Low-level register helpers (peripheral register access only)
// ---------------------------------------------------------------------------

#[inline(always)]
fn rd(addr: u32) -> u32 {
    // SAFETY: callers pass only fixed FDCAN/RCC/FLASH/GPIO register addresses
    // from this module; each is a mapped, aligned 32-bit MMIO register.
    unsafe { read_volatile(addr as *const u32) }
}

#[inline(always)]
fn wr(addr: u32, val: u32) {
    // SAFETY: as `rd`; `addr` is a fixed, mapped, aligned 32-bit MMIO register.
    unsafe { write_volatile(addr as *mut u32, val) }
}

#[inline(always)]
fn modify(addr: u32, clear: u32, set: u32) {
    let v = rd(addr);
    wr(addr, (v & !clear) | set);
}

// ---------------------------------------------------------------------------
// FDCAN1 CanHw implementation
// ---------------------------------------------------------------------------

/// Classic CAN / CAN-FD length ↔ DLC codec (RM0440 §44.4.7, DLC coding).
fn len_to_dlc(len: usize) -> u32 {
    match len {
        0..=8 => len as u32,
        9..=12 => 9,
        13..=16 => 10,
        17..=20 => 11,
        21..=24 => 12,
        25..=32 => 13,
        33..=48 => 14,
        _ => 15,
    }
}

fn dlc_to_len(dlc: u32, fd: bool) -> usize {
    if !fd {
        return (dlc.min(8)) as usize;
    }
    match dlc {
        0..=8 => dlc as usize,
        9 => 12,
        10 => 16,
        11 => 20,
        12 => 24,
        13 => 32,
        14 => 48,
        _ => 64,
    }
}

/// Best-effort bit timing: pick the largest time-quanta count (<= 25) that
/// divides the per-bit clock, then sample at ~87.5%. Returns
/// `(brp, seg1, seg2, sjw)` or `None` when nothing fits.
///
/// References upstream: Katapult `src/stm32/fdcan.c` (`compute_btr`).
fn compute_timing(clock_hz: u32, bitrate: u32) -> Option<(u32, u32, u32, u32)> {
    if bitrate == 0 || clock_hz == 0 {
        return None;
    }
    let bit_clocks = clock_hz / bitrate;
    if bit_clocks < 4 {
        return None;
    }
    let max_qs = bit_clocks.min(25);
    let mut qs = 0;
    for q in (4..=max_qs).rev() {
        if bit_clocks % q == 0 {
            qs = q;
            break;
        }
    }
    if qs == 0 {
        return None;
    }
    let brp = bit_clocks / qs;
    let seg2 = (qs / 8).max(1);
    let seg1 = qs - 1 - seg2;
    if brp == 0 || seg1 == 0 || seg2 == 0 {
        return None;
    }
    Some((brp, seg1, seg2, 1))
}

fn nominal_btr(clock_hz: u32, bitrate: u32) -> Option<u32> {
    let (brp, seg1, seg2, sjw) = compute_timing(clock_hz, bitrate)?;
    if brp > 512 || seg1 > 256 || seg2 > 128 {
        return None;
    }
    Some(((sjw - 1) << 25) | ((brp - 1) << 16) | ((seg1 - 1) << 8) | (seg2 - 1))
}

fn data_btr(clock_hz: u32, bitrate: u32) -> Option<u32> {
    let (brp, seg1, seg2, sjw) = compute_timing(clock_hz, bitrate)?;
    if brp > 32 || seg1 > 32 || seg2 > 16 {
        return None;
    }
    Some(((sjw - 1) << 0) | ((seg2 - 1) << 4) | ((seg1 - 1) << 8) | ((brp - 1) << 16))
}

/// Raw-register FDCAN1 hardware for [`bareboot_framing::CanHw`].
///
/// `node_id` selects the RX filter set exactly like Katapult: the admin ID
/// (`0x3F0`), the node data RX id (`(node_id << 1) + 0x100`) and its TX
/// companion (`+1`). With no assigned id only the admin filter is enabled.
pub struct Fdcan1Hw {
    node_id: u8,
    /// True when a valid FD data-phase bitrate was configured (BRS allowed).
    brs: bool,
}

impl Fdcan1Hw {
    pub fn new(node_id: u8) -> Self {
        let data = HOST_DATA_BITRATE;
        let brs = data != 0 && data_btr(SYSCLK_HZ, data).is_some();
        let mut hw = Self { node_id, brs };
        hw.init();
        hw
    }

    fn data_id(&self) -> u32 {
        (u32::from(self.node_id) << 1) + 0x100
    }

    fn init(&mut self) {
        // Mux the FDCAN1 pins (AF9 on STM32G4: PB8 = RX, PB9 = TX) and reset
        // the peripheral for a clean register state.
        configure_af_pin(CAN_TX_PORT, CAN_TX_PIN, 9);
        configure_af_pin(CAN_RX_PORT, CAN_RX_PIN, 9);
        modify(RCC_APB1RSTR1 as u32, 0, RCC_APB1RSTR1_FDCANRST);
        for _ in 0..8 {
            cortex_m::asm::nop();
        }
        modify(RCC_APB1RSTR1 as u32, RCC_APB1RSTR1_FDCANRST, 0);

        // Leave sleep/config state cleanly, then enter INIT+CCE.
        modify(FDCAN_CCCR, CCCR_CSR_MASK, 0);
        let mut spins = 0u32;
        while rd(FDCAN_CCCR) & CCCR_CSA != 0 && spins < 1_000_000 {
            spins += 1;
        }
        modify(FDCAN_CCCR, 0, CCCR_INIT);
        spins = 0;
        while rd(FDCAN_CCCR) & CCCR_INIT == 0 && spins < 1_000_000 {
            spins += 1;
        }
        modify(FDCAN_CCCR, 0, CCCR_CCE);

        // Disable protocol exception handling (Katapult `FDCAN_CCCR_PXHD`).
        modify(FDCAN_CCCR, 0, CCCR_PXHD);

        if let Some(btr) = nominal_btr(SYSCLK_HZ, HOST_BITRATE) {
            wr(FDCAN_NBTP, btr);
        }

        // Allow FD frames; enable BRS only when a data timing was configured.
        modify(FDCAN_CCCR, 0, CCCR_FDOE);
        if self.brs {
            if let Some(btr) = data_btr(SYSCLK_HZ, HOST_DATA_BITRATE) {
                wr(FDCAN_DBTP, btr);
                modify(FDCAN_CCCR, 0, CCCR_BRSE);
            } else {
                self.brs = false;
            }
        }

        // Tx buffer queue mode (default, Katapult-compatible).
        modify(FDCAN_TXBC, 1 << 24, 0);

        // Standard filter list: admin + (if assigned) data rx/tx.
        let assigned = self.node_id != 0;
        let lss: u32 = if assigned { 3 } else { 1 };
        wr(MSG_STD_FILTER, filter_word(CAN_ADMIN_ID));
        wr(MSG_STD_FILTER + 4, filter_word(self.data_id()));
        wr(MSG_STD_FILTER + 8, filter_word(self.data_id() + 1));
        // ANFS = reject non-matching standard frames; LSS = filter count.
        wr(
            FDCAN_RXGFC,
            (2 << 4) | (lss << 16) | (0 << 24), // ANFS=2, LSS, LSE=0
        );

        // Polling only: no interrupts.
        wr(FDCAN_IE, 0);
        wr(FDCAN_ILS, 0);
        wr(FDCAN_ILE, 0);

        // Leave initialization.
        modify(FDCAN_CCCR, CCCR_CCE, 0);
        modify(FDCAN_CCCR, CCCR_INIT, 0);
        let mut spins = 0u32;
        while rd(FDCAN_CCCR) & CCCR_INIT != 0 && spins < 1_000_000 {
            spins += 1;
        }

        // Assert the transceiver enable pin last.
        assert_can_enable();
    }

    /// Release the peripheral for the application: deassert the transceiver
    /// enable and float the CAN pins.
    pub fn release(&mut self) {
        all_leds_off();
        if let Some((port, pin, active_low)) = CAN_ENABLE_CONFIG {
            configure_output_pin(port, pin, active_low);
        }
        set_pin_analog(CAN_TX_PORT, CAN_TX_PIN);
        set_pin_analog(CAN_RX_PORT, CAN_RX_PIN);
    }
}

// CCCR extra bits used by `init`.
const CCCR_CSR_MASK: u32 = 1 << 4;
const CCCR_CSA: u32 = 1 << 3;

/// Standard filter element: classic filter type, store in Rx FIFO 0,
/// `id` matched with all 11 bits enabled.
///
/// References upstream: Katapult `src/stm32/fdcan.c` (`can_filter`).
fn filter_word(id: u32) -> u32 {
    (0x2 << 30) | (0x1 << 27) | ((id & 0x7FF) << 16) | 0x7FF
}

fn assert_can_enable() {
    if let Some((port, pin, active_low)) = CAN_ENABLE_CONFIG {
        configure_output_pin(port, pin, !active_low);
    }
}

impl CanHw for Fdcan1Hw {
    fn send(&mut self, id: u32, data: &[u8]) -> Result<(), ()> {
        let len = data.len().min(64);
        let fd = len > 8;
        let dlc = len_to_dlc(len);
        let decoded = dlc_to_len(dlc, fd);
        let words = ((decoded + 3) / 4) as u32;

        // Bounded wait for a free Tx buffer.
        let mut spins = 0u32;
        while rd(FDCAN_TXFQS) & TXFQS_TFQF != 0 {
            if spins >= 2_000_000 {
                return Err(());
            }
            spins += 1;
        }
        let txfqs = rd(FDCAN_TXFQS);
        let idx = (txfqs >> TXFQS_TFQPI_SHIFT) & TXFQS_TFQPI_MASK;
        let elem = MSG_TXBUF + idx * FDCAN_ELEM_BYTES;

        // Standard-ID header: ID in bits 28:18, XTD = RTR = 0.
        wr(elem, (id & 0x7FF) << 18);
        let mut hdr1 = dlc << 16;
        if fd {
            hdr1 |= 1 << 21; // FDF
            if self.brs {
                hdr1 |= 1 << 20; // BRS
            }
        }
        wr(elem + 4, hdr1);

        // Payload, little-endian words, zero-filled up to the DLC length.
        let data_base = elem + 8;
        for w in 0..words {
            let mut word = [0u8; 4];
            for (i, byte) in word.iter_mut().enumerate() {
                let off = (w as usize) * 4 + i;
                if off < len {
                    *byte = data[off];
                }
            }
            wr(data_base + w * 4, u32::from_le_bytes(word));
        }

        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        wr(FDCAN_TXBAR, 1 << idx);

        // Bounded wait for this buffer's transmission to complete so the
        // 3-entry Tx queue cannot silently overflow on a dead bus.
        let mut spins = 0u32;
        while rd(FDCAN_TXBTO) & (1 << idx) == 0 {
            if spins >= 4_000_000 {
                break;
            }
            spins += 1;
        }
        Ok(())
    }

    fn try_recv(&mut self, id: &mut u32, data: &mut [u8]) -> Result<usize, ()> {
        let rxf0s = rd(FDCAN_RXF0S);
        if rxf0s & RXF0S_F0FL_MASK == 0 {
            return Err(());
        }
        let idx = (rxf0s >> RXF0S_F0GI_SHIFT) & RXF0S_F0GI_MASK;
        let elem = MSG_RXF0 + idx * FDCAN_ELEM_BYTES;

        let id0 = rd(elem);
        let hdr1 = rd(elem + 4);
        let xtd = id0 & (1 << 30) != 0;
        *id = if xtd {
            id0 & 0x1FFF_FFFF
        } else {
            (id0 >> 18) & 0x7FF
        };
        let dlc = (hdr1 >> 16) & 0xF;
        let fd = hdr1 & (1 << 21) != 0;
        let len = dlc_to_len(dlc, fd);
        let n = len.min(data.len());
        let data_base = elem + 8;
        for (i, slot) in data[..n].iter_mut().enumerate() {
            let word = rd(data_base + ((i / 4) as u32) * 4);
            *slot = (word >> ((i % 4) * 8)) as u8;
        }

        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        // Release the FIFO element.
        wr(FDCAN_RXF0A, idx);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// CAN BusTransport wrapper (adds teardown for the transceiver enable pin)
// ---------------------------------------------------------------------------

/// [`CanBusTransport`] wrapper that releases the FDCAN pins/transceiver
/// before the jump into the application.
pub struct CanTransport(CanBusTransport<Fdcan1Hw>);

impl CanTransport {
    fn new(hw: Fdcan1Hw, node_id: u8) -> Self {
        let mut transport = CanBusTransport::new(hw, node_id);
        transport.set_fd(CAN_USE_FD_FRAMES);
        Self(transport)
    }
}

impl BusTransport for CanTransport {
    fn poll_rx(&mut self, buf: &mut [u8]) -> PollEvent {
        self.0.poll_rx(buf)
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), CoreError> {
        self.0.send_tx(frame)
    }

    fn tx_idle(&self) -> bool {
        self.0.tx_idle()
    }

    fn prepare_for_jump(&mut self) {
        self.0.hw().release();
    }
}

// ---------------------------------------------------------------------------
// Flash
// ---------------------------------------------------------------------------

fn flash_wait_busy() -> Result<(), CoreError> {
    // SAFETY: FLASH_SR/FLASH_CR are mapped STM32G4 flash registers.
    unsafe {
        while read_volatile(FLASH_SR) & (1 << 16) != 0 {
            iwdg_feed();
        }
        let sr = read_volatile(FLASH_SR);
        // OPERR, PROGERR, WRPERR, PGAERR, SIZERR, PGSERR, MISERR, FASTERR.
        let err = sr & 0x03FA;
        if err != 0 {
            write_volatile(FLASH_SR, err | 1); // clear error flags + EOP
            return Err(CoreError::Flash);
        }
        if sr & 1 != 0 {
            write_volatile(FLASH_SR, 1); // clear EOP
        }
    }
    Ok(())
}

fn flash_unlock() {
    // SAFETY: FLASH_KEYR/FLASH_CR are mapped flash registers; the key sequence
    // is the RM0440 unlock protocol.
    unsafe {
        if read_volatile(FLASH_CR) & (1 << 31) != 0 {
            write_volatile(FLASH_KEYR, 0x4567_0123);
            write_volatile(FLASH_KEYR, 0xCDEF_89AB);
        }
    }
}

fn flash_lock() {
    // SAFETY: FLASH_CR is a mapped flash register; LOCK is bit 31.
    modify(FLASH_CR as u32, 0, 1 << 31)
}

fn flash_erase_page(addr: u32) -> Result<(), CoreError> {
    let page = (addr - 0x0800_0000) / PAGE_SIZE as u32;
    flash_unlock();
    // SAFETY: FLASH_CR/FLASH_SR are mapped flash registers; PER = page erase,
    // PNB = page index (bits 3..9), STRT starts the operation.
    unsafe {
        flash_wait_busy()?;
        write_volatile(FLASH_CR, (1 << 1) | ((page & 0x7F) << 3));
        modify(FLASH_CR as u32, 0, 1 << 16);
        let res = flash_wait_busy();
        write_volatile(FLASH_CR, 0);
        flash_lock();
        res
    }
}

fn flash_write(addr: u32, data: &[u8]) -> Result<(), CoreError> {
    if data.len() % 8 != 0 {
        return Err(CoreError::InvalidAddress);
    }
    flash_unlock();
    // SAFETY: FLASH_CR/FLASH_SR are mapped flash registers; PG = programming,
    // and G4 programs one 64-bit double word per operation.
    unsafe {
        flash_wait_busy()?;
        write_volatile(FLASH_CR, 1 << 0); // PG
        let mut dst = addr as *mut u32;
        for chunk in data.chunks_exact(8) {
            write_volatile(dst, u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            write_volatile(dst.add(1), u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
            if let Err(e) = flash_wait_busy() {
                write_volatile(FLASH_CR, 0);
                flash_lock();
                return Err(e);
            }
            dst = dst.add(2);
        }
        write_volatile(FLASH_CR, 0);
        flash_lock();
    }
    Ok(())
}

fn flash_read(addr: u32, out: &mut [u8]) {
    // SAFETY: `addr` is a mapped flash address supplied by the FlashRegion bounds.
    unsafe {
        let src = addr as *const u8;
        for (i, b) in out.iter_mut().enumerate() {
            *b = read_volatile(src.add(i));
        }
    }
}

struct Stm32G4FlashRegion {
    base: u32,
    end: u32,
}

impl FlashRegion for Stm32G4FlashRegion {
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
        if addr < self.base || addr >= self.end || (addr & (PAGE_SIZE as u32 - 1)) != 0 {
            return Err(CoreError::InvalidAddress);
        }
        flash_erase_page(addr)
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        if addr < self.base || addr.saturating_add(data.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        flash_write(addr, data)
    }
    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        if addr < self.base || addr.saturating_add(out.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        flash_read(addr, out);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Watchdog / timer
// ---------------------------------------------------------------------------

fn iwdg_start() {
    // SAFETY: IWDG registers are mapped; /64 prescaler and 0xFFF reload give
    // ~8.2 s at the ~32 kHz LSI, matching the app-side expectation.
    unsafe {
        write_volatile(IWDG_KR, 0xCCCC);
        write_volatile(IWDG_KR, 0x5555);
        write_volatile(IWDG_PR, 4);
        write_volatile(IWDG_RLR, 0x0FFF);
        while read_volatile(IWDG_SR) & 0x03 != 0 {}
        write_volatile(IWDG_KR, 0xAAAA);
    }
}

#[inline(always)]
fn iwdg_feed() {
    // SAFETY: IWDG_KR is a mapped register; 0xAAAA reloads the counter.
    unsafe { write_volatile(IWDG_KR, 0xAAAA) }
}

struct IwdgWatchdog(bool);

impl WatchdogFeed for IwdgWatchdog {
    fn feed(&mut self) {
        if self.0 {
            iwdg_feed();
        }
    }
}

struct SysTickTimer;

impl SysTickTimer {
    fn init() -> Self {
        // SAFETY: SysTick core registers are mapped; 1 ms tick at SYSCLK_HZ.
        unsafe {
            write_volatile(SYST_RVR, (SYSCLK_HZ / 1000) - 1);
            write_volatile(SYST_CVR, 0);
            write_volatile(SYST_CSR, 0x05); // enable, processor clock
        }
        Self
    }
}

impl TickTimer for SysTickTimer {
    fn poll_1ms(&mut self) -> bool {
        // SAFETY: SysTick core register read.
        unsafe { (read_volatile(SYST_CSR) & (1 << 16)) != 0 }
    }
    fn on_heartbeat(&mut self, led_on: bool) {
        universal_led_set(led_on);
    }
}

// ---------------------------------------------------------------------------
// GPIO helpers
// ---------------------------------------------------------------------------

fn gpio_base(port: char) -> Option<u32> {
    if ('A'..='G').contains(&port) {
        Some(GPIO_BASE + ((port as u32) - ('A' as u32)) * 0x0400)
    } else {
        None
    }
}

fn set_pin_analog(port: char, pin: u8) {
    let Some(base) = gpio_base(port) else { return };
    if pin > 15 {
        return;
    }
    let moder = base as *mut u32;
    let shift = (pin as u32) * 2;
    // SAFETY: `moder` is the MODER register of a clock-enabled GPIO port.
    unsafe { write_volatile(moder, read_volatile(moder) | (0x3 << shift)) }
}

fn configure_af_pin(port: char, pin: u8, af: u8) {
    let Some(base) = gpio_base(port) else { return };
    if pin > 15 {
        return;
    }
    let moder = base as *mut u32;
    let otyper = (base + 0x04) as *mut u32;
    let ospeedr = (base + 0x08) as *mut u32;
    let pupdr = (base + 0x0C) as *mut u32;
    let afr = (base + if pin < 8 { 0x20 } else { 0x24 }) as *mut u32;
    let shift2 = (pin as u32) * 2;
    let shift4 = ((pin % 8) as u32) * 4;
    // SAFETY: all pointers are registers of a clock-enabled GPIO port; each
    // read-modify-write only touches this pin's bit fields.
    unsafe {
        write_volatile(moder, (read_volatile(moder) & !(0x03 << shift2)) | (0x02 << shift2));
        write_volatile(otyper, read_volatile(otyper) & !(1u32 << pin));
        write_volatile(ospeedr, read_volatile(ospeedr) | (0x03 << shift2));
        write_volatile(pupdr, (read_volatile(pupdr) & !(0x03 << shift2)) | (0x01 << shift2));
        write_volatile(afr, (read_volatile(afr) & !(0x0F << shift4)) | ((af as u32) << shift4));
    }
}

fn configure_output_pin(port: char, pin: u8, drive_high: bool) {
    let Some(base) = gpio_base(port) else { return };
    if pin > 15 {
        return;
    }
    let moder = base as *mut u32;
    let pupdr = (base + 0x0C) as *mut u32;
    let bsrr = (base + 0x18) as *mut u32;
    let shift = (pin as u32) * 2;
    // SAFETY: registers of a clock-enabled GPIO port; BSRR drive is atomic and
    // the MODER/PUPDR updates only touch this pin.
    unsafe {
        let val = if drive_high {
            1u32 << pin
        } else {
            1u32 << (pin + 16)
        };
        write_volatile(bsrr, val);
        write_volatile(pupdr, read_volatile(pupdr) & !(0x03 << shift));
        write_volatile(moder, (read_volatile(moder) & !(0x03 << shift)) | (0x01 << shift));
    }
}

fn led_set(cfg: Option<(char, u8, bool)>, led_on: bool) {
    if let Some((port, pin, active_low)) = cfg {
        let Some(base) = gpio_base(port) else { return };
        let bsrr = (base + 0x18) as *mut u32;
        let drive_high = led_on ^ active_low;
        let val = if drive_high {
            1u32 << pin
        } else {
            1u32 << (pin + 16)
        };
        // SAFETY: BSRR of a clock-enabled GPIO port; atomic single-pin drive.
        unsafe { write_volatile(bsrr, val) }
    }
}

fn universal_led_set(on: bool) {
    led_set(UNIVERSAL_LED_CONFIG, on);
}
fn power_led_set(on: bool) {
    led_set(POWER_LED_CONFIG, on);
}
fn comm_led_set(on: bool) {
    led_set(COMM_LED_CONFIG, on);
}
fn all_leds_off() {
    universal_led_set(false);
    power_led_set(false);
    comm_led_set(false);
}

fn init_clocks_and_pins() {
    // SAFETY: RCC/GPIO registers are mapped; the writes only set clock-enable
    // bits for the ports/peripherals this platform uses.
    unsafe {
        let mut gpio_clocks: u32 = 0;
        let mut want_port = |port: char| {
            if ('A'..='G').contains(&port) {
                gpio_clocks |= 1u32 << ((port as u32) - ('A' as u32));
            }
        };
        want_port(CAN_TX_PORT);
        want_port(CAN_RX_PORT);
        if let Some((port, _, _)) = CAN_ENABLE_CONFIG {
            want_port(port);
        }
        #[cfg(host_uart_multibus)]
        if let Some((port, _, _)) = HOST_DE_CONFIG {
            want_port(port);
        }
        for sp in INITIAL_SAFE_PINS {
            want_port(sp.port);
        }
        for cfg in [UNIVERSAL_LED_CONFIG, POWER_LED_CONFIG, COMM_LED_CONFIG] {
            if let Some((port, _, _)) = cfg {
                want_port(port);
            }
        }

        write_volatile(RCC_AHB2ENR, read_volatile(RCC_AHB2ENR) | gpio_clocks);
        write_volatile(RCC_APB1ENR1, read_volatile(RCC_APB1ENR1) | RCC_APB1ENR1_FDCANEN);
        #[cfg(host_uart_multibus)]
        write_volatile(RCC_APB2ENR, read_volatile(RCC_APB2ENR) | RCC_APB2ENR_USART1EN);
        // FDCAN kernel clock = PCLK1 (reset default is HSE, which is off here).
        write_volatile(
            RCC_CCIPR,
            (read_volatile(RCC_CCIPR) & !RCC_CCIPR_FDCANSEL_MASK) | RCC_CCIPR_FDCANSEL_PCLK1,
        );
        let _ = read_volatile(RCC_APB1ENR1);
    }

    apply_safe_pins(INITIAL_SAFE_PINS, &mut |port, pin, mode| {
        let Some(base) = gpio_base(port) else { return };
        if pin > 15 {
            return;
        }
        let moder = base as *mut u32;
        let pupdr = (base + 0x0C) as *mut u32;
        let bsrr = (base + 0x18) as *mut u32;
        let shift = (pin as u32) * 2;
        let mask = 0x03u32 << shift;
        // SAFETY: registers of a clock-enabled GPIO port; per-pin fields only.
        unsafe {
            match mode {
                PinMode::OutputLow => {
                    write_volatile(bsrr, 1u32 << (pin + 16));
                    write_volatile(pupdr, read_volatile(pupdr) & !mask);
                    write_volatile(moder, (read_volatile(moder) & !mask) | (0x01 << shift));
                }
                PinMode::OutputHigh => {
                    write_volatile(bsrr, 1u32 << pin);
                    write_volatile(pupdr, read_volatile(pupdr) & !mask);
                    write_volatile(moder, (read_volatile(moder) & !mask) | (0x01 << shift));
                }
                PinMode::InputPullUp => {
                    write_volatile(moder, read_volatile(moder) & !mask);
                    write_volatile(pupdr, (read_volatile(pupdr) & !mask) | (0x01 << shift));
                }
                PinMode::InputPullDown => {
                    write_volatile(moder, read_volatile(moder) & !mask);
                    write_volatile(pupdr, (read_volatile(pupdr) & !mask) | (0x02 << shift));
                }
            }
        }
    });

    for cfg in [UNIVERSAL_LED_CONFIG, POWER_LED_CONFIG, COMM_LED_CONFIG] {
        if let Some((port, pin, active_low)) = cfg {
            configure_output_pin(port, pin, active_low); // drive inactive
        }
    }
    power_led_set(true);
}

// ---------------------------------------------------------------------------
// UART Multibus / RS-485 transport (cfg host_uart_multibus)
// ---------------------------------------------------------------------------

#[cfg(host_uart_multibus)]
const USART1_BASE: u32 = 0x4001_3800;
#[cfg(host_uart_multibus)]
const USART_CR1: *mut u32 = USART1_BASE as *mut u32;
#[cfg(host_uart_multibus)]
const USART_CR2: *mut u32 = (USART1_BASE + 0x04) as *mut u32;
#[cfg(host_uart_multibus)]
const USART_CR3: *mut u32 = (USART1_BASE + 0x08) as *mut u32;
#[cfg(host_uart_multibus)]
const USART_BRR: *mut u32 = (USART1_BASE + 0x0C) as *mut u32;
#[cfg(host_uart_multibus)]
const USART_ISR: *const u32 = (USART1_BASE + 0x1C) as *const u32;
#[cfg(host_uart_multibus)]
const USART_ICR: *mut u32 = (USART1_BASE + 0x20) as *mut u32;
#[cfg(host_uart_multibus)]
const USART_RDR: *const u32 = (USART1_BASE + 0x24) as *const u32;
#[cfg(host_uart_multibus)]
const USART_TDR: *mut u32 = (USART1_BASE + 0x28) as *mut u32;

#[cfg(host_uart_multibus)]
fn de_write(enable: bool) {
    if let Some((port, pin, active_low)) = HOST_DE_CONFIG {
        let Some(base) = gpio_base(port) else { return };
        let bsrr = (base + 0x18) as *mut u32;
        let drive_high = enable ^ active_low;
        let val = if drive_high {
            1u32 << pin
        } else {
            1u32 << (pin + 16)
        };
        // SAFETY: BSRR of a clock-enabled GPIO port; atomic single-pin drive.
        unsafe { write_volatile(bsrr, val) }
    }
}

#[cfg(host_uart_multibus)]
fn uart_multibus_init_pins() {
    configure_af_pin(HOST_UART_TX_PORT, HOST_UART_TX_PIN, HOST_UART_AF);
    configure_af_pin(HOST_UART_RX_PORT, HOST_UART_RX_PIN, HOST_UART_AF);
    if let Some((port, pin, active_low)) = HOST_DE_CONFIG {
        // Idle is the inverse of the active (transmit-enable) level.
        configure_output_pin(port, pin, active_low);
    }
}

#[cfg(host_uart_multibus)]
struct G4UartMultibusHal {
    iwdg_active: bool,
}

#[cfg(host_uart_multibus)]
impl G4UartMultibusHal {
    fn new(iwdg_active: bool) -> Self {
        uart_multibus_init_pins();
        // SAFETY: USART1 and its pins are clock-enabled; CR1 is configured
        // for 8N1 with UE | RE | TE and the 115200 boot tier.
        unsafe {
            write_volatile(USART_CR1, 0);
            write_volatile(USART_CR2, 0);
            write_volatile(USART_CR3, 0);
            let brr = (SYSCLK_HZ / bareboot_protocol::multibus::BOOT_BAUD).max(16);
            write_volatile(USART_BRR, brr);
            write_volatile(USART_ICR, 0xFFFF_FFFF);
            write_volatile(USART_CR1, (1 << 0) | (1 << 2) | (1 << 3)); // UE | RE | TE
        }
        de_write(false);
        Self { iwdg_active }
    }
}

#[cfg(host_uart_multibus)]
impl UartMultibusHal for G4UartMultibusHal {
    fn set_tx_mode(&mut self, _mode: bareboot_framing::BusDriveMode) {
        // RS-485 half-duplex: direction is driven by DE, not the TX pin mode.
    }

    fn set_baud(&mut self, baud: u32) {
        // SAFETY: BRR is written only while UE is cleared; CR1 is restored.
        unsafe {
            let cr1 = read_volatile(USART_CR1);
            write_volatile(USART_CR1, cr1 & !1);
            let brr = (SYSCLK_HZ / baud.max(1200)).max(16);
            write_volatile(USART_BRR, brr);
            write_volatile(USART_CR1, cr1 | 1);
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        // SAFETY: ISR/RDR are mapped; RDR is read only when RXNE is set.
        unsafe {
            let isr = read_volatile(USART_ISR);
            let errs = isr & 0x0F; // PE | FE | NE | ORE
            if errs != 0 {
                write_volatile(USART_ICR, errs);
            }
            if isr & (1 << 5) != 0 {
                if self.iwdg_active {
                    iwdg_feed();
                }
                Some((read_volatile(USART_RDR) & 0xFF) as u8)
            } else {
                None
            }
        }
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: TDR is written only after TXE is set.
        unsafe {
            let mut spins = 0u32;
            while (read_volatile(USART_ISR) & (1 << 7)) == 0 && spins < 200_000 {
                spins += 1;
            }
            write_volatile(USART_TDR, byte as u32);
        }
        if self.iwdg_active {
            iwdg_feed();
        }
    }

    fn wait_tx_complete(&mut self) {
        // Poll TC (never TXE) so the stop bit has left the shift register.
        // SAFETY: ISR is a read-only status register.
        let mut spins = 0u32;
        while unsafe { (read_volatile(USART_ISR) & (1 << 6)) == 0 } && spins < 500_000 {
            if self.iwdg_active {
                iwdg_feed();
            }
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
        // SAFETY: ICR sticky-error bits are write-1-to-clear.
        unsafe {
            let errs = read_volatile(USART_ISR) & 0x0F;
            if errs != 0 {
                write_volatile(USART_ICR, errs);
            }
        }
    }

    fn set_rx_enabled(&mut self, enable: bool) {
        // SAFETY: USART_CR1.RE (bit 2) toggles receiver without disabling UE.
        unsafe {
            let cr1 = read_volatile(USART_CR1);
            if enable {
                write_volatile(USART_CR1, cr1 | (1 << 2));
            } else {
                write_volatile(USART_CR1, cr1 & !(1 << 2));
            }
        }
    }

    fn flush_rx(&mut self) {
        // SAFETY: Drain RDR while RXNE (bit 5) is set to discard single-wire echo.
        unsafe {
            let mut spins = 0u32;
            while (read_volatile(USART_ISR) & (1 << 5)) != 0 && spins < 64 {
                let _ = read_volatile(USART_RDR);
                spins += 1;
            }
        }
    }
}

#[cfg(host_uart_multibus)]
struct UartMultibusBootTransport {
    inner: UartMultibusTransport<G4UartMultibusHal>,
    comm_pulse_ms: u16,
}

#[cfg(host_uart_multibus)]
impl UartMultibusBootTransport {
    fn new(node_addr: u8, node_uid: u64, iwdg_active: bool) -> Self {
        Self {
            inner: UartMultibusTransport::new(
                G4UartMultibusHal::new(iwdg_active),
                node_addr,
                node_uid,
                MultibusNodeState::Bootloader,
            ),
            comm_pulse_ms: 0,
        }
    }
}

#[cfg(host_uart_multibus)]
impl BusTransport for UartMultibusBootTransport {
    fn poll_rx(&mut self, buf: &mut [u8]) -> PollEvent {
        self.inner.poll_rx(buf)
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), CoreError> {
        self.comm_pulse_ms = 50;
        comm_led_set(true);
        self.inner.send_tx(frame)
    }

    fn tx_idle(&self) -> bool {
        self.inner.tx_idle()
    }

    fn on_tick_1ms(&mut self) {
        if self.comm_pulse_ms > 0 {
            self.comm_pulse_ms -= 1;
            if self.comm_pulse_ms == 0 {
                comm_led_set(false);
            }
        }
        self.inner.on_tick_1ms();
    }

    fn wait_tx_drain(&mut self) {
        self.inner.wait_tx_drain();
    }

    fn prepare_for_jump(&mut self) {
        self.inner.wait_tx_drain();
        all_leds_off();
        write_app_handoff_mailbox_uart_multibus(self.inner.own_addr(), self.inner.baud());
        // SAFETY: disable USART1 and tri-state the UART/DE pins before jump.
        unsafe {
            write_volatile(USART_CR1, 0);
            for (port, pin) in [
                (HOST_UART_TX_PORT, HOST_UART_TX_PIN),
                (HOST_UART_RX_PORT, HOST_UART_RX_PIN),
            ] {
                if let Some(base) = gpio_base(port) {
                    let moder = base as *mut u32;
                    let shift = (pin as u32) * 2;
                    write_volatile(moder, (read_volatile(moder) & !(0x03 << shift)) | (0x03 << shift));
                }
            }
            if let Some((port, pin, _)) = HOST_DE_CONFIG {
                if let Some(base) = gpio_base(port) {
                    let moder = base as *mut u32;
                    let shift = (pin as u32) * 2;
                    write_volatile(moder, (read_volatile(moder) & !(0x03 << shift)) | (0x03 << shift));
                }
            }
        }
    }
}

#[cfg(host_uart_multibus)]
type PlatformTransport = UartMultibusBootTransport;
#[cfg(not(host_uart_multibus))]
type PlatformTransport = CanTransport;

// ---------------------------------------------------------------------------
// Platform
// ---------------------------------------------------------------------------

struct Stm32G4Platform {
    uid: [u8; 12],
    reset_reason: ResetReason,
    mailbox_req: bool,
    transport: PlatformTransport,
    iwdg_active: bool,
    timer: SysTickTimer,
}

impl BootPlatform for Stm32G4Platform {
    type Flash = Stm32G4FlashRegion;
    type CommitFlash = Stm32G4FlashRegion;
    type Transport = PlatformTransport;
    type Watchdog = IwdgWatchdog;
    type Timer = SysTickTimer;
    type Arch = CortexMArch;

    fn boot_config(&self) -> BootConfig {
        BootConfig {
            protocol_version: 1,
            app_base: APP_BASE,
            app_end: APP_END,
            commit_base: COMMIT_BASE,
            block_size: BLOCK_SIZE,
            mcu_type: b"stm32g431cb",
            software_version: SOFTWARE_VERSION,
            uid: self.uid,
        }
    }

    fn ram_bounds(&self) -> (u32, u32) {
        (RAM_START, RAM_END)
    }

    fn boot_window_ms(&self) -> u32 {
        BOOT_WINDOW_MS
    }

    fn idle_timeout_ms(&self) -> Option<u32> {
        Some(BOOTLOADER_IDLE_TIMEOUT_MS)
    }

    fn mailbox_addr(&self) -> Option<u32> {
        Some(MAILBOX_ADDR)
    }

    fn legacy_cookie_addr(&self) -> Option<u32> {
        Some(RAM_END - 8)
    }

    fn boot_loop_guard_addr(&self) -> Option<usize> {
        Some(GUARD_ADDR as usize)
    }

    fn reset_reason(&self) -> ResetReason {
        self.reset_reason
    }

    fn read_mailbox_request(&mut self) -> bool {
        self.mailbox_req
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
            Stm32G4FlashRegion { base: APP_BASE, end: APP_END },
            Stm32G4FlashRegion { base: COMMIT_BASE, end: COMMIT_BASE + COMMIT_SIZE as u32 },
            self.transport,
            IwdgWatchdog(self.iwdg_active),
            self.timer,
        )
    }
}

fn read_mailbox_request(fallback_addr: u8) -> (bool, u8) {
    let stack_cookie = check_and_clear_bootloader_request(GUARD_ADDR as usize);
    // SAFETY: MAILBOX_ADDR is the aligned 32-byte cross-reset SRAM slot reserved
    // by the partition layout; the bootloader owns it during the boot window.
    let mb = unsafe { read_volatile(MAILBOX_ADDR as *const SoftResetMailbox) };
    if mb.is_valid() {
        let req = mb.magic == REQUEST_BOOTLOADER;
        let addr = if (0x08..=0x77).contains(&mb.dynamic_node_id) {
            mb.dynamic_node_id
        } else {
            fallback_addr
        };
        // SAFETY: clearing the 8-byte magic header of the mailbox we just read.
        unsafe { write_volatile(MAILBOX_ADDR as *mut u64, 0) };
        return (req || stack_cookie, addr);
    }
    let legacy = check_and_clear_bootloader_request((RAM_END - 8) as usize);
    (legacy || stack_cookie, fallback_addr)
}

pub fn run() -> ! {
    // SAFETY: RCC_CSR is a mapped register; RMVF clears the sticky reset flags.
    let (reset_reason, uid_words) = unsafe {
        let csr = read_volatile(RCC_CSR);
        write_volatile(RCC_CSR, csr | RCC_CSR_RMVF);
        let reason = if csr & (RCC_CSR_IWDGRSTF | RCC_CSR_WWDGRSTF) != 0 {
            ResetReason::Watchdog
        } else if csr & RCC_CSR_SFTRSTF != 0 {
            ResetReason::Software
        } else {
            ResetReason::PowerOn
        };
        let words = [
            read_volatile(UID_BASE as *const u32),
            read_volatile((UID_BASE + 4) as *const u32),
            read_volatile((UID_BASE + 8) as *const u32),
        ];
        (reason, words)
    };

    let mut uid = [0u8; 12];
    for i in 0..3 {
        uid[i * 4..i * 4 + 4].copy_from_slice(&uid_words[i].to_le_bytes());
    }
    let fallback_addr = provisioned_static_addr(&uid_words);
    let (mailbox_req, node_addr) = read_mailbox_request(fallback_addr);

    init_clocks_and_pins();
    iwdg_start();

    #[cfg(host_uart_multibus)]
    let transport = UartMultibusBootTransport::new(
        node_addr,
        bareboot_protocol::multibus::node_uid_from_uid(&uid),
        true,
    );
    #[cfg(not(host_uart_multibus))]
    let transport = CanTransport::new(Fdcan1Hw::new(node_addr), node_addr);

    let platform = Stm32G4Platform {
        uid,
        reset_reason,
        mailbox_req,
        transport,
        iwdg_active: true,
        timer: SysTickTimer::init(),
    };

    BootRunner::<Stm32G4Platform, PAGE_SIZE, COMMIT_SIZE, 16>::new(platform).run()
}

// ---------------------------------------------------------------------------
// Vector table, panic handler, minimal mem routines
// ---------------------------------------------------------------------------

/// Spurious/unused-vector handler: park forever.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __boot_default_handler() {
    loop {
        cortex_m::asm::nop();
    }
}

/// Interrupt vector table: no FDCAN interrupts are enabled (polling only), so
/// every slot parks. Sized to cover FDCAN1_IT0/IT1 (IRQ 21/22).
#[unsafe(link_section = ".vector_table.interrupts")]
#[unsafe(no_mangle)]
pub static __INTERRUPTS: [unsafe extern "C" fn(); 23] = [__boot_default_handler; 23];

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    CortexMArch::system_reset()
}

#[inline(never)]
#[unsafe(no_mangle)]
#[allow(suspicious_runtime_symbol_definitions)]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: `i + 4 <= n` keeps both accesses inside the caller's buffers.
        let v = unsafe { (src.add(i) as *const u32).read_unaligned() };
        unsafe { (dst.add(i) as *mut u32).write_unaligned(v) };
        i += 4;
    }
    while i < n {
        // SAFETY: `i < n` bound as above.
        unsafe { dst.add(i).write(src.add(i).read()) };
        i += 1;
    }
    dst
}

#[inline(never)]
#[unsafe(no_mangle)]
#[allow(suspicious_runtime_symbol_definitions)]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if (dst as usize) < (src as usize) {
        // SAFETY: forwarding to memcpy; forward copy is overlap-safe for dst < src.
        unsafe { memcpy(dst, src, n) }
    } else {
        let mut i = n;
        while i > 0 {
            i -= 1;
            // SAFETY: backwards copy keeps src[i] unread-until-copied.
            unsafe { dst.add(i).write(src.add(i).read()) };
        }
        dst
    }
}

// AEABI aliases: same bodies, zero wrapper cost (avoids the memcpy recursion
// trap documented in the stm32h503 platform).
#[cfg(target_arch = "arm")]
core::arch::global_asm!(
    ".global __aeabi_memcpy\n.set __aeabi_memcpy, memcpy\n",
    ".global __aeabi_memcpy4\n.set __aeabi_memcpy4, memcpy\n",
    ".global __aeabi_memmove\n.set __aeabi_memmove, memmove\n",
);

#[inline(never)]
unsafe fn memset_impl(dst: *mut u8, v: u8, n: usize) {
    let w = (v as u32) * 0x0101_0101;
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: `i + 4 <= n` bound.
        unsafe { (dst.add(i) as *mut u32).write_unaligned(w) };
        i += 4;
    }
    while i < n {
        // SAFETY: `i < n` bound.
        unsafe { dst.add(i).write(v) };
        i += 1;
    }
}

#[unsafe(no_mangle)]
#[allow(suspicious_runtime_symbol_definitions)]
pub unsafe extern "C" fn memset(dst: *mut u8, v: i32, n: usize) -> *mut u8 {
    // SAFETY: forwarding to the impl with caller-guaranteed validity.
    unsafe { memset_impl(dst, v as u8, n) };
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __aeabi_memset(dst: *mut u8, n: usize, v: i32) {
    // SAFETY: AEABI arg order (dst, n, byte) -> impl (dst, byte, n).
    unsafe { memset_impl(dst, v as u8, n) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __aeabi_memset4(dst: *mut u8, n: usize, v: i32) {
    // SAFETY: AEABI arg order (dst, n, byte) -> impl (dst, byte, n).
    unsafe { memset_impl(dst, v as u8, n) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __aeabi_memclr(dst: *mut u8, n: usize) {
    // SAFETY: forwarding to the impl with caller-guaranteed validity.
    unsafe { memset_impl(dst, 0, n) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __aeabi_memclr4(dst: *mut u8, n: usize) {
    // SAFETY: forwarding to the impl with caller-guaranteed validity.
    unsafe { memset_impl(dst, 0, n) };
}

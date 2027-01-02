#![no_std]


use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{
    apply_safe_pins, check_and_clear_bootloader_request, ArchBoot, BootConfig, BootPlatform,
    BootRunner, CoreError, FlashRegion, PinMode, ResetReason, TickTimer,
    WatchdogFeed,
};
#[cfg(host_i3c)]
use bareboot_protocol::ccc;
use bareboot_protocol::{SoftResetMailbox, REQUEST_BOOTLOADER};
#[cfg(any(host_i3c, host_uart, host_uart_multibus))]
use bareboot_core::{BusTransport, PollEvent};
#[cfg(any(host_i2c, host_uart, host_usb))]
use bareboot_core::runner::write_app_handoff_mailbox;
#[cfg(host_uart_multibus)]
use bareboot_core::runner::write_app_handoff_mailbox_uart_multibus;
use core::ptr::{read_volatile, write_volatile};

include!(concat!(env!("OUT_DIR"), "/board_config_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/safe_pins_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/status_led_generated.rs"));
include!(concat!(env!("OUT_DIR"), "/transport_arbiter_generated.rs"));

/// Magic-tagged flash slot holding the per-board static I2C address.
///
/// `flash_bareboot_swd.py --addr 0xNN` locates `b"BBADDR01"` in the linked
/// `.bin` and patches the following byte before SWD programming, so one
/// compiled bootloader binary serves every joint. Referenced upstream:
/// `bareBoot/scripts/flash_bareboot_swd.py`, `openspec/.../design.md` section 2.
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
/// compile-time `HOST_STATIC_ADDR`, then the silicon-UID fallback.
///
/// A volatile read is required so the patched byte is fetched from flash at
/// runtime rather than constant-folded by the compiler.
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

const BOOT_LOOP_GUARD_ADDR: usize = 0x2000_7FD0;
const LEGACY_COOKIE_ADDR: usize = 0x2000_7FF8;

const BOOTLOADER_IDLE_TIMEOUT_MS: u32 = 30_000;
#[cfg(host_i3c)]
const I3C2_IDLE_RESET_MS: u32 = 2_000;
const SYSCLK_HZ: u32 = 32_000_000; // STM32H503 reset HSIDIV=/2 (32 MHz)

const SYST_CSR: *mut u32 = 0xE000_E010 as *mut u32;
const SYST_RVR: *mut u32 = 0xE000_E014 as *mut u32;
const SYST_CVR: *mut u32 = 0xE000_E018 as *mut u32;

#[cfg(host_i2c)]
const BLOCK_SIZE: usize = 64;
#[cfg(not(host_i2c))]
const BLOCK_SIZE: usize = 1008;

#[cfg(host_i3c)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-i3c-0.2";
#[cfg(host_i2c)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-i2c-0.3";
#[cfg(host_uart)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-uart-0.1";
#[cfg(host_uart_multibus)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-uart-multibus-0.1";
#[cfg(host_usb)]
const SOFTWARE_VERSION: &[u8] = b"bareboot-usb-0.1";

// RCC (Non-Secure)
const RCC_BASE: u32 = 0x4402_0C00;
#[cfg(host_i3c)]
const RCC_I3C_RSTR: *mut u32 = (RCC_BASE + RCC_I3C_RSTR_OFFSET) as *mut u32;
const RCC_AHB1ENR: *mut u32 = (RCC_BASE + 0x088) as *mut u32;
const RCC_AHB2ENR: *mut u32 = (RCC_BASE + 0x08C) as *mut u32;
#[cfg(host_i3c)]
const RCC_I3C_ENR: *mut u32 = (RCC_BASE + RCC_I3C_ENR_OFFSET) as *mut u32;
const RCC_RSR: *mut u32 = (RCC_BASE + 0x0F4) as *mut u32;
#[cfg(host_i3c)]
const I3C_RCC_MASK: u32 = 1 << RCC_I3C_BIT;
// Active-host RCC enable/reset aliases: I3C builds keep the original APB3/APB1L
// I3C bit; I2C builds use APB1LRSTR/APB1LENR bits 21 (I2C1) / 22 (I2C2).
#[cfg(host_i2c)]
const RCC_I2C_RSTR: *mut u32 = (RCC_BASE + RCC_I2C_RSTR_OFFSET) as *mut u32;
#[cfg(host_i2c)]
const HOST_RCC_ENR: *mut u32 = (RCC_BASE + RCC_I2C_ENR_OFFSET) as *mut u32;
#[cfg(host_i2c)]
const HOST_RCC_MASK: u32 = 1 << RCC_I2C_BIT;
#[cfg(host_i3c)]
const HOST_RCC_ENR: *mut u32 = RCC_I3C_ENR;
#[cfg(host_i3c)]
const HOST_RCC_MASK: u32 = I3C_RCC_MASK;
#[cfg(any(host_uart, host_uart_multibus))]
const HOST_RCC_ENR: *mut u32 = (RCC_BASE + 0x0A4) as *mut u32; // RCC_APB2ENR
#[cfg(any(host_uart, host_uart_multibus))]
const HOST_RCC_MASK: u32 = 1 << 14; // USART1EN
#[cfg(host_usb)]
const HOST_RCC_ENR: *mut u32 = (RCC_BASE + 0x0A4) as *mut u32; // RCC_APB2ENR
#[cfg(host_usb)]
const HOST_RCC_MASK: u32 = 1 << 22; // USBEN
const RSR_RMVF: u32 = 1 << 23;
const RSR_SFTRSTF: u32 = 1 << 28;
const RSR_IWDGRSTF: u32 = 1 << 29;
const RSR_WWDGRSTF: u32 = 1 << 30;

// GPIOA..GPIOH (Non-Secure)
const GPIOA_BASE: u32 = 0x4202_0000;
#[cfg(host_i2c)]
const HOST_SCL_GPIO_IDR: *const u32 =
    (GPIOA_BASE + ((HOST_SCL_PORT as u32) - ('A' as u32)) * 0x0400 + 0x10) as *const u32;
#[cfg(host_i2c)]
const HOST_SCL_MASK: u32 = 1 << (HOST_SCL_PIN as u32);
#[cfg(host_i2c)]
const HOST_SDA_GPIO_IDR: *const u32 =
    (GPIOA_BASE + ((HOST_SDA_PORT as u32) - ('A' as u32)) * 0x0400 + 0x10) as *const u32;
#[cfg(host_i2c)]
const HOST_SDA_MASK: u32 = 1 << (HOST_SDA_PIN as u32);

// FLASH (Non-Secure)
const FLASH_BASE: u32 = 0x4002_2000;
const FLASH_NSKEYR: *mut u32 = (FLASH_BASE + 0x04) as *mut u32;
const FLASH_OPTKEYR: *mut u32 = (FLASH_BASE + 0x0C) as *mut u32;
const FLASH_OPTCR: *mut u32 = (FLASH_BASE + 0x1C) as *mut u32;
const FLASH_NSSR: *mut u32 = (FLASH_BASE + 0x20) as *mut u32;
const FLASH_NSCR: *mut u32 = (FLASH_BASE + 0x28) as *mut u32;
const FLASH_NSCCR: *mut u32 = (FLASH_BASE + 0x30) as *mut u32;
const FLASH_OPTSR_CUR: *const u32 = (FLASH_BASE + 0x50) as *const u32;
const FLASH_OPTSR_PRG: *mut u32 = (FLASH_BASE + 0x54) as *mut u32;
const FLASH_WRPSGN1R_CUR: *const u32 = (FLASH_BASE + 0xE8) as *const u32;
const FLASH_WRPSGN1R_PRG: *mut u32 = (FLASH_BASE + 0xEC) as *mut u32;

// IWDG (Independent Watchdog)
const IWDG_BASE: u32 = 0x4000_3000;
const IWDG_KR: *mut u32 = IWDG_BASE as *mut u32;
const IWDG_PR: *mut u32 = (IWDG_BASE + 0x04) as *mut u32;
const IWDG_RLR: *mut u32 = (IWDG_BASE + 0x08) as *mut u32;
const IWDG_SR: *const u32 = (IWDG_BASE + 0x0C) as *const u32;

// I3C peripheral registers (base from board_config_generated.rs)
#[cfg(host_i3c)]
const I3C2_CFGR: *mut u32 = (I3C_BASE + 0x04) as *mut u32;
#[cfg(host_i3c)]
const I3C2_RDR: *const u32 = (I3C_BASE + 0x10) as *const u32;
#[cfg(host_i3c)]
const I3C2_TDR: *mut u32 = (I3C_BASE + 0x18) as *mut u32;
#[cfg(host_i3c)]
const I3C2_TGTTDR: *mut u32 = (I3C_BASE + 0x24) as *mut u32;
#[cfg(host_i3c)]
const I3C2_SER: *const u32 = (I3C_BASE + 0x34) as *const u32;
#[cfg(host_i3c)]
const I3C2_RMR: *const u32 = (I3C_BASE + 0x40) as *const u32;
#[cfg(host_i3c)]
const I3C2_EVR: *const u32 = (I3C_BASE + 0x50) as *const u32;
#[cfg(host_i3c)]
const I3C2_CEVR: *mut u32 = (I3C_BASE + 0x58) as *mut u32;
#[cfg(host_i3c)]
const I3C2_DEVR0: *mut u32 = (I3C_BASE + 0x60) as *mut u32;
#[cfg(host_i3c)]
const I3C2_MAXRLR: *mut u32 = (I3C_BASE + 0x90) as *mut u32;
#[cfg(host_i3c)]
const I3C2_MAXWLR: *mut u32 = (I3C_BASE + 0x94) as *mut u32;
#[cfg(host_i3c)]
const I3C2_TIMINGR0: *mut u32 = (I3C_BASE + 0xA0) as *mut u32;
#[cfg(host_i3c)]
const I3C2_TIMINGR1: *mut u32 = (I3C_BASE + 0xA4) as *mut u32;
#[cfg(host_i3c)]
const I3C2_TIMINGR2: *mut u32 = (I3C_BASE + 0xA8) as *mut u32;
#[cfg(host_i3c)]
const I3C2_BCR: *mut u32 = (I3C_BASE + 0xC0) as *mut u32;
#[cfg(host_i3c)]
const I3C2_DCR: *mut u32 = (I3C_BASE + 0xC4) as *mut u32;
#[cfg(host_i3c)]
const I3C2_EPIDR: *mut u32 = (I3C_BASE + 0xD4) as *mut u32;

#[cfg(host_i3c)]
const CFGR_RXFLUSH: u32 = 1 << 9;
#[cfg(host_i3c)]
const CFGR_TXFLUSH: u32 = 1 << 13;

// I3C_EVR bits (verified against STM32H5 i3c_v1.rs)
#[cfg(host_i3c)]
const EVR_TXFEF: u32 = 1 << 1;
#[cfg(host_i3c)]
const EVR_TXFNFF: u32 = 1 << 4;
#[cfg(host_i3c)]
const EVR_RXFNEF: u32 = 1 << 5;
#[cfg(host_i3c)]
const EVR_FCF: u32 = 1 << 9;
#[cfg(host_i3c)]
const EVR_RXTGTENDF: u32 = 1 << 10;
#[cfg(host_i3c)]
const EVR_ERRF: u32 = 1 << 11;
#[cfg(host_i3c)]
const EVR_WKPF: u32 = 1 << 21;
#[cfg(host_i3c)]
const EVR_DAUPDF: u32 = 1 << 24;
#[cfg(host_i3c)]
const EVR_RSTF: u32 = 1 << 27;

// Native I2C target registers (STM32H5 I2C v2; base from board_config_generated.rs).
#[cfg(host_i2c)]
const I2C_CR1: *mut u32 = (I2C_BASE + 0x00) as *mut u32;
#[cfg(host_i2c)]
const I2C_OAR1: *mut u32 = (I2C_BASE + 0x08) as *mut u32;
#[cfg(host_i2c)]
const I2C_TIMINGR: *mut u32 = (I2C_BASE + 0x10) as *mut u32;
#[cfg(host_i2c)]
const I2C_ISR: *const u32 = (I2C_BASE + 0x18) as *const u32;
#[cfg(host_i2c)]
const I2C_ICR: *mut u32 = (I2C_BASE + 0x1C) as *mut u32;
#[cfg(host_i2c)]
const I2C_RXDR: *const u32 = (I2C_BASE + 0x24) as *const u32;
#[cfg(host_i2c)]
const I2C_TXDR: *mut u32 = (I2C_BASE + 0x28) as *mut u32;

// I2C_ISR/ICR flag bits (also used as the matching ICR *CF bit positions).
#[cfg(host_i2c)]
const I2C_ISR_TXE: u32 = 1 << 0;
#[cfg(host_i2c)]
const I2C_CR1_PE: u32 = 1 << 0;
#[cfg(host_i2c)]
const I2C_CR1_TXIE: u32 = 1 << 1;
#[cfg(host_i2c)]
const I2C_CR1_RXIE: u32 = 1 << 2;
#[cfg(host_i2c)]
const I2C_CR1_ADDRIE: u32 = 1 << 3;
#[cfg(host_i2c)]
const I2C_CR1_STOPIE: u32 = 1 << 5;
#[cfg(host_i2c)]
const I2C_CR1_ERRIE: u32 = 1 << 7;
#[cfg(host_i2c)]
const I2C_CR1_NOSTRETCH: u32 = 1 << 17; // CR1.NOSTRETCH (stm32-metapac `i2c_v2` Cr1)
/// Final pump CR1: PE | NOSTRETCH | RXIE | TXIE.
/// SBC (bit 16) is deliberately CLEAR: slave byte control only matters when
/// firmware programs CR2.NBYTES (embassy's `slave_start` pattern); the pump
/// ignores NBYTES entirely and must behave like the bench-proven PE-only
/// polled path (SBC=0, NBYTES=0, RXNE/TXIS per byte). Bench evidence
/// (2026-12-08) showed polled RX dead with bit17 alone AND with bit17+SBC,
/// so the pump must not depend on either behavior — SBC=0 keeps NBYTES=0
/// from ever stretching the clock after a byte.
///
/// ADDRIE/STOPIE/ERRIE deliberately stay CLEAR: those flags are owned by
/// the framing poll (cleared via ICR there), and enabling their level
/// interrupts without clearing them in the pump ISR livelocks the CPU in
/// the handler (bench-proven 2026-12-08: 20/20 PC samples inside the pump
/// ISR during a CONNECT flood, poll loop starved, no frame ever
/// dispatched). Only RXNE/TXIS — self-clearing on data-register access —
/// need wirespeed servicing.
#[cfg(host_i2c)]
const I2C_CR1_PUMP: u32 = I2C_CR1_PE | I2C_CR1_NOSTRETCH | I2C_CR1_RXIE | I2C_CR1_TXIE;

// I2C_ISR bits used by the pump/HAL virtualization.
#[cfg(host_i2c)]
const I2C_ISR_TXIS: u32 = 1 << 1;
#[cfg(host_i2c)]
const I2C_ISR_RXNE: u32 = 1 << 2;
/// NVIC blocks (Cortex-M33): ISER/ICER word arrays + per-IRQ priority bytes.
#[cfg(any(host_i2c, host_uart_multibus))]
const NVIC_ISER: *mut u32 = 0xE000_E100 as *mut u32;
#[cfg(any(host_i2c, host_uart_multibus))]
const NVIC_ICER: *mut u32 = 0xE000_E180 as *mut u32;
#[cfg(host_i2c)]
const NVIC_IPR_BASE: u32 = 0xE000_E400;
/// USART1 IRQ number on STM32H503 (RM0492 / stm32-metapac `stm32h503kb`: 58).
#[cfg(host_uart_multibus)]
const USART1_IRQ: u32 = 58;
/// I2C EV/ER IRQ numbers (RM0492 interrupt table): I2C1_EV=51/I2C1_ER=52,
/// I2C2_EV=53/I2C2_ER=54. Selected by the generated `I2C_BASE`.
#[cfg(host_i2c)]
const I2C_EV_IRQ: u32 = if I2C_BASE == 0x4000_5800 { 53 } else { 51 };
#[cfg(host_i2c)]
const I2C_ER_IRQ: u32 = I2C_EV_IRQ + 1;
#[cfg(host_i2c)]
const I2C_OAR1_OA1EN: u32 = 1 << 15;
// 32 MHz HSI, compatible with both 400 kHz Fm and 1 MHz Fm+ target mode:
// PRESC=0 (31.25 ns), SCLDEL=3 (125 ns), SDADEL=1 (31.25 ns).
#[cfg(host_i2c)]
const I2C_TIMINGR_400K: u32 = (3 << 20) | (1 << 16) | (25 << 8) | 51;

const UID_BASE: u32 = 0x08FF_F800;

/// Spurious/unused-vector handler: park forever (only the I2C EV/ER vectors
/// below are ever unmasked, so this is unreachable in normal operation).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __boot_default_handler() {
    loop {
        cortex_m::asm::nop();
    }
}

/// I2C event/error vector handlers (IRQ 51..54 on STM32H503, RM0492:
/// I2C1_EV=51, I2C1_ER=52, I2C2_EV=53, I2C2_ER=54). Both instances share the
/// pump body; only the configured instance's interrupts are unmasked.
#[cfg(host_i2c)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn I2C1_EV() {
    i2c_pump_isr();
}
#[cfg(host_i2c)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn I2C1_ER() {
    i2c_pump_isr();
}
#[cfg(host_i2c)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn I2C2_EV() {
    i2c_pump_isr();
}
#[cfg(host_i2c)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn I2C2_ER() {
    i2c_pump_isr();
}

#[cfg(host_uart_multibus)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn USART1() {
    usart1_rx_isr();
}

#[unsafe(link_section = ".vector_table.interrupts")]
#[unsafe(no_mangle)]
// Interrupt table sized to the highest used IRQ (USART1 = 58 on STM32H503,
// I2C2_ER = 54): every unused slot parks in the default handler. The arch
// layer masks all NVIC enables before jumping to the app.
pub static __INTERRUPTS: [unsafe extern "C" fn(); 59] = {
    let mut table: [unsafe extern "C" fn(); 59] = [__boot_default_handler; 59];
    #[cfg(host_i2c)]
    {
        table[51] = I2C1_EV;
        table[52] = I2C1_ER;
        table[53] = I2C2_EV;
        table[54] = I2C2_ER;
    }
    #[cfg(host_uart_multibus)]
    {
        table[58] = USART1;
    }
    table
};

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    CortexMArch::system_reset()
}

fn iwdg_start() {
    unsafe {
        write_volatile(IWDG_KR, 0xCCCC);
        write_volatile(IWDG_KR, 0x5555);
        write_volatile(IWDG_PR, 4); // /64 -> ~500 Hz
        // ~8.2 s timeout ((4095+1)*64/32kHz): matches the BareFOC app-side
        // expectation (bareFOC/src/hal.rs iwdg_init ~8 s). The app inherits
        // this running watchdog at jump and must reach its first feed within
        // the window — 2 s proved too short for app startup on hardware
        // (watchdog reset loop instead of booting), 8 s bounds real hangs
        // while allowing sensor/flash init to complete.
        write_volatile(IWDG_RLR, 0x0FFF);
        while read_volatile(IWDG_SR) & 0x03 != 0 {}
        write_volatile(IWDG_KR, 0xAAAA);
    }
}

#[inline(always)]
fn iwdg_feed() {
    unsafe {
        write_volatile(IWDG_KR, 0xAAAA);
    }
}

struct IwdgWatchdog(bool);

impl WatchdogFeed for IwdgWatchdog {
    #[inline(always)]
    fn feed(&mut self) {
        if self.0 {
            iwdg_feed();
        }
    }
}

unsafe fn flash_unlock() {
    unsafe {
        if read_volatile(FLASH_NSCR) & 1 != 0 {
            write_volatile(FLASH_NSKEYR, 0x4567_0123);
            write_volatile(FLASH_NSKEYR, 0xCDEF_89AB);
        }
        write_volatile(FLASH_NSCCR, 0x00FE_0000);
    }
}

unsafe fn flash_lock() {
    unsafe {
        write_volatile(FLASH_NSCR, read_volatile(FLASH_NSCR) | 1);
    }
}

unsafe fn flash_wait_busy() -> Result<(), CoreError> {
    unsafe {
        while read_volatile(FLASH_NSSR) & 1 != 0 {
            iwdg_feed();
        }
        let sr = read_volatile(FLASH_NSSR);
        if sr & 0x00EE_0000 != 0 {
            write_volatile(FLASH_NSCCR, 0x00FE_0000);
            return Err(CoreError::Flash);
        }
        Ok(())
    }
}

unsafe fn flash_erase_sector(addr: u32) -> Result<(), CoreError> {
    let rel = addr - 0x0800_0000;
    let bank_bit: u32 = if rel >= 0x1_0000 { 1 << 31 } else { 0 };
    let sector = ((rel & 0xFFFF) / PAGE_SIZE as u32) & 0x7F;
    unsafe {
        flash_unlock();
        flash_wait_busy()?;
        write_volatile(FLASH_NSCR, bank_bit | (1 << 2) | (1 << 5) | (sector << 6));
        let res = flash_wait_busy();
        write_volatile(FLASH_NSCR, 0);
        flash_lock();
        res
    }
}

unsafe fn flash_write_quads(addr: u32, data: &[u8]) -> Result<(), CoreError> {
    if data.len() % 16 != 0 {
        return Err(CoreError::InvalidAddress);
    }
    unsafe {
        flash_unlock();
        flash_wait_busy()?;
        write_volatile(FLASH_NSCR, 1 << 1); // PG
        let mut dst = addr as *mut u32;
        for chunk in data.chunks_exact(16) {
            let src = chunk.as_ptr() as *const u32;
            write_volatile(dst, src.read_unaligned());
            write_volatile(dst.add(1), src.add(1).read_unaligned());
            write_volatile(dst.add(2), src.add(2).read_unaligned());
            write_volatile(dst.add(3), src.add(3).read_unaligned());
            if let Err(e) = flash_wait_busy() {
                write_volatile(FLASH_NSCR, 0);
                flash_lock();
                return Err(e);
            }
            dst = dst.add(4);
        }
        write_volatile(FLASH_NSCR, 0);
        flash_lock();
    }
    Ok(())
}

unsafe fn flash_read_volatile(addr: u32, out: &mut [u8]) {
    unsafe {
        let src = addr as *const u8;
        for (i, b) in out.iter_mut().enumerate() {
            *b = read_volatile(src.add(i));
        }
    }
}

fn ensure_sector0_wrp_and_bor() {
    unsafe {
        let wrp_cur = read_volatile(FLASH_WRPSGN1R_CUR);
        let opt_cur = read_volatile(FLASH_OPTSR_CUR);
        if (wrp_cur & 0x03) == 0 && (opt_cur & 0x03) == 0x03 {
            return;
        }
        while read_volatile(FLASH_NSSR) & 1 != 0 {}
        write_volatile(FLASH_NSCCR, 0x00FE_0000);
        if read_volatile(FLASH_OPTCR) & 1 != 0 {
            write_volatile(FLASH_OPTKEYR, 0x0819_2A3B);
            write_volatile(FLASH_OPTKEYR, 0x4C5D_6E7F);
            while read_volatile(FLASH_OPTCR) & 1 != 0 {}
        }
        write_volatile(FLASH_WRPSGN1R_PRG, wrp_cur & !0x03); // Bits [1:0] = 00 protects Sectors 0..1 (16 KiB)
        write_volatile(FLASH_OPTSR_PRG, (opt_cur & !0x03) | 0x03); // BOR Level 3 (~2.7 V)
        write_volatile(FLASH_OPTCR, read_volatile(FLASH_OPTCR) | (1 << 1)); // OPTSTRT
        while read_volatile(FLASH_OPTCR) & (1 << 1) != 0 {
            iwdg_feed();
        }
        write_volatile(FLASH_OPTCR, read_volatile(FLASH_OPTCR) | 1); // OPTLOCK
    }
}

struct Stm32H5FlashRegion {
    base: u32,
    end: u32,
}

impl FlashRegion for Stm32H5FlashRegion {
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
        unsafe { flash_erase_sector(addr) }
    }

    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        if addr < self.base || addr.saturating_add(data.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        unsafe { flash_write_quads(addr, data) }
    }

    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        if addr < self.base || addr.saturating_add(out.len() as u32) > self.end {
            return Err(CoreError::InvalidAddress);
        }
        unsafe { flash_read_volatile(addr, out) };
        Ok(())
    }
}

struct SysTickTimer;

impl SysTickTimer {
    fn init() -> Self {
        unsafe {
            write_volatile(SYST_RVR, (SYSCLK_HZ / 1000) - 1);
            write_volatile(SYST_CVR, 0);
            write_volatile(SYST_CSR, 0x05); // Enable, processor clock
        }
        Self
    }
}

impl TickTimer for SysTickTimer {
    fn poll_1ms(&mut self) -> bool {
        unsafe { (read_volatile(SYST_CSR) & (1 << 16)) != 0 }
    }

    fn on_heartbeat(&mut self, led_on: bool) {
        universal_led_set(led_on);
    }
}

#[cfg(host_i3c)]
struct I3c2Transport {
    node_addr: u8,
    uid_mix: u32,
    iwdg_active: bool,
    rx_buf: [u8; 256],
    rx_len: usize,
    tx_idle: bool,
    sda_low_ms: u32,
    i3c_idle_ms: u32,
    comm_pulse_ms: u16,
}

#[cfg(host_i3c)]
impl I3c2Transport {
    fn new(node_addr: u8, uid_mix: u32, iwdg_active: bool) -> Self {
        init_i3c2(node_addr, uid_mix);
        Self {
            node_addr,
            uid_mix,
            iwdg_active,
            rx_buf: [0u8; 256],
            rx_len: 0,
            tx_idle: true,
            sda_low_ms: 0,
            i3c_idle_ms: 0,
            comm_pulse_ms: 0,
        }
    }
}

#[cfg(host_i3c)]
impl BusTransport for I3c2Transport {
    fn has_activity(&mut self) -> bool {
        let evr_tick = unsafe { read_volatile(I3C2_EVR) };
        if (evr_tick & (EVR_FCF | EVR_RXFNEF | EVR_DAUPDF | EVR_RSTF)) != 0 {
            self.i3c_idle_ms = 0;
            true
        } else {
            false
        }
    }

    fn on_tick_1ms(&mut self) {
        if self.comm_pulse_ms > 0 {
            self.comm_pulse_ms -= 1;
            if self.comm_pulse_ms == 0 {
                comm_led_set(false);
            }
        }
        unsafe {
            self.i3c_idle_ms = self.i3c_idle_ms.saturating_add(1);
            let sda_low = (read_volatile(HOST_SDA_GPIO_IDR) & HOST_SDA_MASK) == 0;
            let bus_progress = (read_volatile(I3C2_EVR)
                & (EVR_FCF | EVR_RXFNEF | EVR_DAUPDF | EVR_RSTF | EVR_ERRF))
                != 0;
            if !sda_low || bus_progress {
                self.sda_low_ms = 0;
            } else {
                self.sda_low_ms = self.sda_low_ms.saturating_add(1);
            }

            // Recover I3C2 either on stuck SDA (>=50 ms) or prolonged idle (>=2 s).
            let stuck_sda = self.sda_low_ms >= 50;
            let devr0 = read_volatile(I3C2_DEVR0);
            let idle_unassigned = self.i3c_idle_ms >= I3C2_IDLE_RESET_MS && (devr0 & 1) == 0;
            let idle_assigned = self.i3c_idle_ms >= I3C2_IDLE_RESET_MS && (devr0 & 1) != 0;
            if stuck_sda || idle_unassigned {
                reset_i3c2_bus();
                init_i3c2(self.node_addr, self.uid_mix);
                if stuck_sda && (devr0 & 1) != 0 {
                    write_volatile(I3C2_DEVR0, devr0);
                }
                self.rx_len = 0;
                self.tx_idle = true;
                self.sda_low_ms = 0;
                self.i3c_idle_ms = 0;
            } else if idle_assigned {
                let _ = read_volatile(I3C2_SER);
                write_volatile(I3C2_CEVR, EVR_ERRF | EVR_WKPF | EVR_FCF | EVR_RXTGTENDF);
                let cfgr = read_volatile(I3C2_CFGR);
                write_volatile(I3C2_CFGR, (cfgr & !1) | CFGR_RXFLUSH | CFGR_TXFLUSH);
                write_volatile(I3C2_CFGR, cfgr | 1);
                self.rx_len = 0;
                self.tx_idle = true;
                self.i3c_idle_ms = 0;
            }
        }
    }

    fn poll_rx(&mut self, buf: &mut [u8]) -> PollEvent {
        unsafe {
            let evr = read_volatile(I3C2_EVR);
            let mut event = PollEvent::None;

            if evr & EVR_RSTF != 0 {
                write_volatile(I3C2_CEVR, EVR_RSTF);
                write_volatile(I3C2_DEVR0, read_volatile(I3C2_DEVR0) & !1);
                write_volatile(I3C2_TGTTDR, 0);
                write_volatile(I3C2_CFGR, read_volatile(I3C2_CFGR) | CFGR_RXFLUSH | CFGR_TXFLUSH);
                self.rx_len = 0;
                self.tx_idle = true;
                return PollEvent::BusReset;
            }

            if evr & EVR_DAUPDF != 0 {
                write_volatile(I3C2_CEVR, EVR_DAUPDF);
                let rmr = read_volatile(I3C2_RMR);
                let rcode = ((rmr >> 8) & 0xFF) as u8;
                if rcode == ccc::DIRECT_RSTDAA {
                    write_volatile(I3C2_DEVR0, read_volatile(I3C2_DEVR0) & !1);
                } else {
                    event = PollEvent::BusActivity;
                }
            }

            if evr & (EVR_ERRF | EVR_WKPF) != 0 {
                let _ = read_volatile(I3C2_SER);
                write_volatile(I3C2_CEVR, EVR_ERRF | EVR_WKPF | EVR_FCF | EVR_RXTGTENDF);
                let cfgr = read_volatile(I3C2_CFGR);
                write_volatile(I3C2_CFGR, (cfgr & !1) | CFGR_RXFLUSH | CFGR_TXFLUSH);
                write_volatile(I3C2_CFGR, cfgr | 1);
                self.rx_len = 0;
            }

            while read_volatile(I3C2_EVR) & EVR_RXFNEF != 0 {
                let b = (read_volatile(I3C2_RDR) & 0xFF) as u8;
                if self.rx_len < self.rx_buf.len() {
                    self.rx_buf[self.rx_len] = b;
                    self.rx_len += 1;
                }
            }

            let evr_end = read_volatile(I3C2_EVR);
            if evr_end & (EVR_FCF | EVR_RXTGTENDF) != 0 {
                while read_volatile(I3C2_EVR) & EVR_RXFNEF != 0 {
                    let b = (read_volatile(I3C2_RDR) & 0xFF) as u8;
                    if self.rx_len < self.rx_buf.len() {
                        self.rx_buf[self.rx_len] = b;
                        self.rx_len += 1;
                    }
                }
                write_volatile(I3C2_CEVR, EVR_FCF | EVR_RXTGTENDF);

                let rcode = ((read_volatile(I3C2_RMR) >> 8) & 0xFF) as u8;
                if rcode == ccc::DIRECT_SETDASA && self.rx_len >= 1 {
                    let da = (self.rx_buf[0] >> 1) & 0x7F;
                    if (0x08..=0x77).contains(&da) {
                        write_volatile(I3C2_DEVR0, ((da as u32) << 1) | 1);
                        event = PollEvent::BusActivity;
                    }
                    self.rx_len = 0;
                } else if self.rx_len > 0 {
                    let copy_len = self.rx_len.min(buf.len());
                    buf[..copy_len].copy_from_slice(&self.rx_buf[..copy_len]);
                    self.rx_len = 0;
                    return PollEvent::Frame(copy_len);
                }
            }

            event
        }
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), CoreError> {
        self.comm_pulse_ms = 50;
        comm_led_set(true);
        unsafe {
            self.tx_idle = false;
            write_volatile(I3C2_TGTTDR, 0);
            write_volatile(I3C2_CFGR, read_volatile(I3C2_CFGR) | CFGR_TXFLUSH);
            for _ in 0..64 {
                if read_volatile(I3C2_EVR) & EVR_TXFEF != 0 {
                    break;
                }
            }
            write_volatile(I3C2_TGTTDR, (1 << 16) | (frame.len() as u32));
            let mut tx_pos = 0usize;
            let mut wait_spins: u32 = 0;
            while tx_pos < frame.len() && wait_spins < 2_000_000 {
                if self.iwdg_active {
                    iwdg_feed();
                }
                let ev = read_volatile(I3C2_EVR);
                if ev & EVR_TXFNFF != 0 {
                    write_volatile(I3C2_TDR, frame[tx_pos] as u32);
                    tx_pos += 1;
                    wait_spins = 0;
                    continue;
                }
                if ev & (EVR_RXFNEF | EVR_ERRF | EVR_RSTF | EVR_DAUPDF) != 0 {
                    break;
                }
                wait_spins += 1;
            }
            self.tx_idle = tx_pos >= frame.len();
            Ok(())
        }
    }

    fn tx_idle(&self) -> bool {
        self.tx_idle
    }

    fn wait_tx_drain(&mut self) {
        // Brief delay to allow final private_read to finish clocking out
        for _ in 0..200_000 {
            cortex_m::asm::nop();
        }
    }

    fn prepare_for_jump(&mut self) {
        all_leds_off();
        unsafe {
            reset_i3c2_bus();
            set_pin_analog(HOST_SCL_PORT, HOST_SCL_PIN);
            set_pin_analog(HOST_SDA_PORT, HOST_SDA_PIN);
        }
    }
}

// ---------------------------------------------------------------------------
// Native I2C target transport (`#[cfg(host_i2c)]`)
// ---------------------------------------------------------------------------

/// Native I2C target transport bound to the per-board static 7-bit address.
///
/// Wire framing (`0x01 0x88 ... 0x99 0x03` with CRC-16/0x8408) is handled by
/// `bareboot_protocol::scan` in `BootRunner`; this transport only moves raw
/// bytes between the I2C peripheral and the runner's dispatch buffers.
/// Referenced upstream: `source/Arduino-FOC` Katapult I2C target conventions
/// and `bareBoot/docs/handsfree-app-updates.md` section 6.
/// STM32H503 register-level HAL for the universal I2C target transport in
/// `bareboot-framing` (state machine logic moved verbatim; this impl only
/// touches registers/GPIO/LEDs — see `init_i2c_target`/`recover_i2c_target`).
#[cfg(host_i2c)]
struct H5I2cHal {
    node_addr: u8,
}

#[cfg(host_i2c)]
impl H5I2cHal {
    fn new(node_addr: u8) -> Self {
        Self { node_addr }
    }
}

/// STM32H503 I2C target transport (universal implementation in bareboot-framing).
#[cfg(host_i2c)]
type I2cTargetTransport = bareboot_framing::I2cTargetTransport<H5I2cHal>;

/// Configure a host pin as open-drain (I2C requires wired-AND SCL/SDA).
#[cfg(host_i2c)]
fn set_pin_open_drain(port: char, pin: u8) {
    if !('A'..='H').contains(&port) || pin > 15 {
        return;
    }
    let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
    let otyper = (gpio_base + 0x04) as *mut u32;
    let odr = (gpio_base + 0x14) as *mut u32;
    // SAFETY: `otyper`/`odr` are registers of a valid, clock-enabled GPIO
    // port; the read-modify-writes only touch this single pin's bits.
    unsafe {
        write_volatile(otyper, read_volatile(otyper) | (1u32 << pin));
        // In AF/open-drain mode ODR still controls the output transistor.
        // Leaving it at 0 drives SDA/SCL low forever and wedges the shared
        // bus (target ISR BUSY stuck, controller sees no address ACK).
        write_volatile(odr, read_volatile(odr) | (1u32 << pin));
    }
}

// ---------------------------------------------------------------------------
// I2C IRQ byte pump (NOSTRETCH enabler)
// ---------------------------------------------------------------------------
//
// Bench evidence (2026-12-08): CR1.NOSTRETCH alone breaks the *polled*
// slave RX path at 400 kHz–1 MHz — with no stretch budget the firmware must
// drain RXDR / refill TXDR within one byte time, which the polling loop
// cannot guarantee while it services other work. The pump ISR moves bytes
// HW<->ring at interrupt priority 0; the framing transport keeps owning
// ADDR/STOPF/error flags (pump never touches ICR), so all D1/D2/D3/H13
// semantics in `bareboot-framing` are preserved. Byte order is ring FIFO on
// both directions; one capacity slot is sacrificed for full/empty
// discrimination without a separate length counter.

#[cfg(host_i2c)]
const PUMP_RX_CAP: usize = 256;
#[cfg(host_i2c)]
const PUMP_TX_CAP: usize = 256;

#[cfg(host_i2c)]
static mut PUMP_RX_BUF: [u8; PUMP_RX_CAP] = [0; PUMP_RX_CAP];
#[cfg(host_i2c)]
static mut PUMP_RX_HEAD: usize = 0;
#[cfg(host_i2c)]
static mut PUMP_RX_TAIL: usize = 0;
#[cfg(host_i2c)]
static mut PUMP_TX_BUF: [u8; PUMP_TX_CAP] = [0; PUMP_TX_CAP];
#[cfg(host_i2c)]
static mut PUMP_TX_HEAD: usize = 0;
#[cfg(host_i2c)]
static mut PUMP_TX_TAIL: usize = 0;
/// Pump arming flag: cleared around CR1/NVIC reconfig and at jump teardown
/// so a late/pending vector can never move bytes against a half-configured
/// peripheral. Volatile byte accesses keep ISR/main views coherent.
#[cfg(host_i2c)]
static mut PUMP_ACTIVE: bool = false;

#[cfg(host_i2c)]
#[inline(always)]
fn pump_active() -> bool {
    // SAFETY: single aligned byte in .bss; volatile so ISR/main agree.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(PUMP_ACTIVE)) }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_set_active(on: bool) {
    // SAFETY: see `pump_active`.
    unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_ACTIVE), on) }
}

#[cfg(host_i2c)]
fn pump_reset() {
    // SAFETY: callers invoke this with the pump disarmed (CR1=0) so the ISR
    // cannot observe the transient head/tail state.
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_HEAD), 0usize);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_TAIL), 0usize);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_HEAD), 0usize);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_TAIL), 0usize);
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_rx_push(b: u8) -> bool {
    // SAFETY: ISR-only producer; head advanced last (release via volatile).
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_HEAD));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_TAIL));
        let next = (head + 1) % PUMP_RX_CAP;
        if next == tail {
            return false; // full: byte dropped (host CRC/retry recovers)
        }
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_BUF).cast::<u8>().add(head), b);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_HEAD), next);
        true
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_rx_pop() -> Option<u8> {
    // SAFETY: main-context consumer; tail advanced after the byte is copied out.
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_HEAD));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_TAIL));
        if head == tail {
            return None;
        }
        let b = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_BUF).cast::<u8>().add(tail));
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_TAIL), (tail + 1) % PUMP_RX_CAP);
        Some(b)
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_rx_nonempty() -> bool {
    // SAFETY: volatile aligned word reads of head/tail.
    unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_HEAD))
            != core::ptr::read_volatile(core::ptr::addr_of!(PUMP_RX_TAIL))
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_rx_clear() {
    // SAFETY: called with interrupts masked (PRIMASK) so the ISR cannot
    // race head/tail.
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_HEAD), 0usize);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_RX_TAIL), 0usize);
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_tx_push(b: u8) -> bool {
    // SAFETY: main-context producer (HAL `write_txdr`); drop-on-full is
    // unreachable for well-formed framing traffic (send_tx flushes staging
    // first and a frame is ≤192 B < capacity-1).
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_HEAD));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_TAIL));
        let next = (head + 1) % PUMP_TX_CAP;
        if next == tail {
            return false;
        }
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_BUF).cast::<u8>().add(head), b);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_HEAD), next);
        true
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_tx_pop() -> Option<u8> {
    // SAFETY: ISR-only consumer; tail advanced after copying the byte out.
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_HEAD));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_TAIL));
        if head == tail {
            return None;
        }
        let b = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_BUF).cast::<u8>().add(tail));
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_TAIL), (tail + 1) % PUMP_TX_CAP);
        Some(b)
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_tx_nonempty() -> bool {
    // SAFETY: volatile aligned word reads of head/tail.
    unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_HEAD))
            != core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_TAIL))
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_tx_has_space() -> bool {
    // SAFETY: volatile aligned word reads of head/tail.
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_HEAD));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(PUMP_TX_TAIL));
        (head + 1) % PUMP_TX_CAP != tail
    }
}

#[cfg(host_i2c)]
#[inline(always)]
fn pump_tx_clear() {
    // SAFETY: aligned word write; ISR may concurrently read head/tail but
    // never writes them except tail (advanced only after a successful pop,
    // and a racing pop's byte is discarded by the caller's HW TXDR flush).
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_HEAD), 0usize);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(PUMP_TX_TAIL), 0usize);
    }
}

/// Pump ISR body: move bytes HW<->rings only. ADDR/STOPF/NACKF/error flags
/// are deliberately NOT cleared here — the framing poll owns them via ICR
/// (H13 tx_pos reset, STOPF frame delivery, D2/D3 BusError recovery).
/// TX padding mirrors framing's preload model: when staging is empty the
/// ISR drives 0xFF so a master clocking past the staged reply reads the
/// same filler the polled path produced.
#[cfg(host_i2c)]
fn i2c_pump_isr() {
    if !pump_active() {
        return;
    }
    // SAFETY: I2C_ISR/RXDR are read-only status/data; TXDR writes follow a
    // TXIS sighting in this same entry. Loops are bounded by the hardware
    // clearing RXNE/TXIS on data-register access (plus a defensive cap).
    unsafe {
        let mut guard = 0u32;
        while read_volatile(I2C_ISR) & I2C_ISR_RXNE != 0 && guard < 300 {
            let b = (read_volatile(I2C_RXDR) & 0xFF) as u8;
            let _ = pump_rx_push(b); // drop on full: frame CRC fails, host retries
            guard += 1;
        }
        guard = 0;
        while read_volatile(I2C_ISR) & I2C_ISR_TXIS != 0 && guard < 300 {
            match pump_tx_pop() {
                Some(b) => {
                    write_volatile(I2C_TXDR, b as u32);
                }
                None => {
                    // Staging empty but the master wants a byte: NEVER pad
                    // eagerly (bench-proven 2026-12-08: empty-pop 0xFF writes
                    // interleave the staged reply with filler because the
                    // framing poll stages at poll cadence, not wirespeed).
                    // Mask TXIE and wait; HAL `write_txdr` unmasks it on the
                    // next stage. In stretch mode SCL simply holds; in
                    // NOSTRETCH mode the byte NAKs and the host retries.
                    let cr1 = read_volatile(I2C_CR1);
                    write_volatile(I2C_CR1, cr1 & !I2C_CR1_TXIE);
                    break;
                }
            }
            guard += 1;
        }
    }
}

#[cfg(host_i2c)]
fn nvic_enable_prio0(irq: u32) {
    // SAFETY: NVIC IPR byte for `irq` + ISER word/bit; priority 0 is the
    // highest urgency (preempts all other bootloader work incl. SysTick).
    unsafe {
        write_volatile((NVIC_IPR_BASE + irq) as *mut u8, 0u8);
        write_volatile(NVIC_ISER.add((irq / 32) as usize), 1u32 << (irq % 32));
    }
}

#[cfg(host_i2c)]
fn nvic_disable(irq: u32) {
    // SAFETY: NVIC ICER word/bit clear.
    unsafe {
        write_volatile(NVIC_ICER.add((irq / 32) as usize), 1u32 << (irq % 32));
    }
}

/// Bind the I2C peripheral to its static address and enable it.
#[cfg(host_i2c)]
fn init_i2c_target(static_addr: u8) {
    configure_af_pin(HOST_SCL_PORT, HOST_SCL_PIN, HOST_AF);
    configure_af_pin(HOST_SDA_PORT, HOST_SDA_PIN, HOST_AF);
    set_pin_open_drain(HOST_SCL_PORT, HOST_SCL_PIN);
    set_pin_open_drain(HOST_SDA_PORT, HOST_SDA_PIN);
    // SAFETY: all pointers below are STM32H503 I2C/RCC registers mapped in the
    // non-secure peripheral address space; PE is cleared before changing
    // OAR1/TIMINGR so no transaction can observe a half-configured peripheral.
    // The pump is armed only after the ring state is reset and immediately
    // before the final CR1 write; NVIC enables come last so no vector can
    // fire against a half-configured peripheral.
    pump_set_active(false);
    // SAFETY: see above; ring indices are only touched with the pump disarmed.
    unsafe {
        write_volatile(I2C_CR1, 0);
        write_volatile(I2C_OAR1, I2C_OAR1_OA1EN | (((static_addr as u32) & 0x7F) << 1));
        write_volatile(I2C_TIMINGR, I2C_TIMINGR_400K);
        write_volatile(I2C_ICR, 0xFFFF_FFFF);
    }
    pump_reset();
    pump_set_active(true);
    // SAFETY: final CR1 form (PE | NOSTRETCH | ADDRIE | RXIE | TXIE |
    // STOPIE | ERRIE, SBC clear — see `I2C_CR1_PUMP`). NOSTRETCH: busy
    // periods (flash erase/program) NAK instead of holding SCL low, so
    // peer nodes on the shared bus remain unaffected; hosts retry BusNak.
    // The IRQ pump services RXNE/TXIS at priority 0 within one byte time.
    unsafe {
        write_volatile(I2C_CR1, I2C_CR1_PUMP);
    }
    nvic_enable_prio0(I2C_EV_IRQ);
    nvic_enable_prio0(I2C_ER_IRQ);
}

/// RCC-level reset of the I2C peripheral (used for stuck-SDA recovery).
#[cfg(host_i2c)]
fn reset_i2c_bus() {
    // Disarm the pump first: the RCC reset below drops CR1, and a pending
    // vector must not move bytes against the resetting peripheral.
    pump_set_active(false);
    // SAFETY: `RCC_I2C_RSTR` is the APB1LRSTR register for the selected I2C
    // instance; toggling only its reset bit cannot affect unrelated peripherals.
    unsafe {
        write_volatile(I2C_CR1, 0);
        let rstr = read_volatile(RCC_I2C_RSTR);
        write_volatile(RCC_I2C_RSTR, rstr | HOST_RCC_MASK);
        for _ in 0..8 {
            cortex_m::asm::nop();
        }
        write_volatile(RCC_I2C_RSTR, rstr & !HOST_RCC_MASK);
    }
}

/// Recover from BERR/OVR/ARLO/TIMEOUT with a `PE = 0 -> 1` toggle.
#[cfg(host_i2c)]
fn recover_i2c_target(static_addr: u8) {
    // SAFETY: I2C register block is mapped and clock-enabled; disabling PE
    // before rewriting OAR1/TIMINGR is the documented error-recovery sequence.
    // Pump disarmed across the PE toggle; stale ring bytes from the aborted
    // transfer are dropped (framing also resets its RX/TX state on errors).
    pump_set_active(false);
    unsafe {
        write_volatile(I2C_CR1, 0);
        write_volatile(I2C_ICR, 0xFFFF_FFFF);
        for _ in 0..8 {
            cortex_m::asm::nop();
        }
        write_volatile(I2C_OAR1, I2C_OAR1_OA1EN | (((static_addr as u32) & 0x7F) << 1));
        write_volatile(I2C_TIMINGR, I2C_TIMINGR_400K);
    }
    pump_reset();
    pump_set_active(true);
    // SAFETY: same final pump CR1 as init — recovery must restore the full
    // no-stretch + interrupt configuration, never a stretching one.
    unsafe {
        write_volatile(I2C_CR1, I2C_CR1_PUMP);
    }
}

#[cfg(host_i2c)]
static BUSY_IDLE_POLLS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

#[cfg(host_i2c)]
impl bareboot_framing::I2cTargetHal for H5I2cHal {
    fn init(&mut self) {
        BUSY_IDLE_POLLS.store(0, core::sync::atomic::Ordering::Relaxed);
        init_i2c_target(self.node_addr);
    }

    fn read_isr(&mut self) -> u32 {
        // SAFETY: I2C_ISR is a read-only status register; I2C_ICR is W1C.
        let mut hw = unsafe { read_volatile(I2C_ISR) };
        const I2C_ISR_BUSY: u32 = 1 << 15;
        if (hw & I2C_ISR_BUSY) != 0 && !self.scl_low() && !self.sda_low() {
            let polls = BUSY_IDLE_POLLS
                .load(core::sync::atomic::Ordering::Relaxed)
                .saturating_add(1);
            BUSY_IDLE_POLLS.store(polls, core::sync::atomic::Ordering::Relaxed);
            if polls >= 5_000 {
                BUSY_IDLE_POLLS.store(0, core::sync::atomic::Ordering::Relaxed);
                recover_i2c_target(self.node_addr);
                // SAFETY: I2C_ISR is a read-only status register.
                hw = unsafe { read_volatile(I2C_ISR) };
            }
        } else {
            BUSY_IDLE_POLLS.store(0, core::sync::atomic::Ordering::Relaxed);
        }
        // In NOSTRETCH mode, OVR (bit 10) latches whenever the master polls
        // READ while TXDR is empty (e.g. during flash erase/program). That
        // TX underrun is expected polling, not a bus error — clear OVRCF and
        // mask OVR so framing's ERROR_MASK does not wipe tx_buf or reset the
        // writer session.
        // If OVR latches during a WRITE (DIR == 0), the target missed RX
        // bytes while stalled in flash and NAKed the transfer: discard any
        // orphaned partial bytes in the RX ring/RXDR so the controller's
        // retry starts cleanly instead of appending onto a torn frame.
        const I2C_ISR_OVR: u32 = 1 << 10;
        const I2C_ISR_DIR: u32 = 1 << 16;
        if hw & I2C_ISR_OVR != 0 {
            if (hw & I2C_ISR_DIR) == 0 {
                cortex_m::interrupt::free(|_| unsafe {
                    pump_rx_clear();
                    while (read_volatile(I2C_ISR) & I2C_ISR_RXNE) != 0 {
                        let _ = read_volatile(I2C_RXDR);
                    }
                    hw &= !I2C_ISR_RXNE;
                });
            }
            unsafe { write_volatile(I2C_ICR, I2C_ISR_OVR) };
            hw &= !I2C_ISR_OVR;
        }
        // Virtualize RXNE: synthesized while the pump ring holds bytes the
        // framing poll has not consumed yet (the ISR drains HW RXDR at
        // priority 0, so HW RXNE alone would under-report queued bytes).
        // TXIS stays a hardware passthrough here (on_tick progress +
        // tx_drained use it); framing's preload loop is bounded by
        // `tx_stage_ready` (ring space) instead — see the trait hook.
        // ADDR/STOPF/BUSY/error bits pass through untouched — the pump
        // never clears them (framing owns ICR).
        if pump_rx_nonempty() {
            hw | I2C_ISR_RXNE
        } else {
            hw
        }
    }

    fn write_icr(&mut self, value: u32) {
        // SAFETY: I2C_ICR is write-1-to-clear for the flags being cleared.
        unsafe { write_volatile(I2C_ICR, value) }
    }

    fn read_rxdr(&mut self) -> u8 {
        // Ring first (ISR-drained bytes, FIFO order); fall back to the HW
        // data register for the race window where RXNE set but the ISR has
        // not run yet. The pop-or-HW-read choice MUST be atomic w.r.t. the
        // pump ISR: if the ISR preempts between the pop miss and the HW
        // read, it drains the FIFO byte into the ring and the fallback
        // HW read then returns a stale duplicate byte, corrupting the
        // frame stream (bench-proven 2026-12-08). PRIMASK section makes
        // check+consume indivisible (microseconds; ISR latency unaffected
        // in practice at our polling cadence).
        cortex_m::interrupt::free(|_| {
            if let Some(b) = pump_rx_pop() {
                return b;
            }
            // SAFETY: I2C_RXDR read only called when RXNE is set.
            unsafe { (read_volatile(I2C_RXDR) & 0xFF) as u8 }
        })
    }

    fn write_txdr(&mut self, byte: u8) {
        // Stage into TXDR directly if both the pump ring and HW TXDR are empty
        // (required in NOSTRETCH mode so byte 0 is already loaded before ADDR
        // arrives; otherwise STM32 I2C v2 latches OVR and shifts 0xFF).
        // Subsequent bytes queue into the pump TX ring for the ISR to drain
        // on TXIS. Masked with PRIMASK so the ISR cannot race the empty check.
        cortex_m::interrupt::free(|_| unsafe {
            if !pump_tx_nonempty() && (read_volatile(I2C_ISR) & I2C_ISR_TXE) != 0 {
                write_volatile(I2C_TXDR, byte as u32);
                let cr1 = read_volatile(I2C_CR1);
                write_volatile(I2C_CR1, cr1 | I2C_CR1_TXIE);
            } else if pump_tx_push(byte) {
                let cr1 = read_volatile(I2C_CR1);
                write_volatile(I2C_CR1, cr1 | I2C_CR1_TXIE);
            }
        });
    }

    fn tx_stage_ready(&mut self) -> bool {
        // Ring-space gating (see trait hook): framing stages the entire
        // frame + 0xFF pads until the ring fills, instead of one byte per
        // HW-TXIS sighting at poll cadence.
        pump_tx_has_space()
    }

    fn flush_txdr(&mut self) {
        // Drop staged-but-unsent bytes first (STOPF/send_tx boundaries).
        // Masked: the ISR pop must not interleave with the head/tail reset.
        // then the existing HW flush so the next master read begins at
        // tx_buf[0] (H5 quirk, preserved from the original transport).
        cortex_m::interrupt::free(|_| pump_tx_clear());
        // SAFETY: writing TXE to the ISR address flushes any stale TXDR
        // preload so the next master read begins at tx_buf[0] (H5 quirk,
        // preserved from the original transport).
        unsafe { write_volatile(I2C_ISR as *mut u32, I2C_ISR_TXE) }
    }

    fn tx_drained(&mut self) -> bool {
        // Drained = staging empty AND the peripheral TXDR has shifted out
        // (TXE). TXE is the right terminal condition: it proves the last
        // staged byte actually left TXDR toward the master. BUSY would
        // over-wait (it stays set until STOP/bus-free, past the point the
        // reply is safely consumed), and TXIS would under-wait (it merely
        // means TXDR wants the *next* byte).
        // SAFETY: I2C_ISR is a read-only status register.
        !pump_tx_nonempty() && (unsafe { read_volatile(I2C_ISR) } & I2C_ISR_TXE) != 0
    }

    fn scl_low(&mut self) -> bool {
        // SAFETY: GPIO IDR is read-only.
        unsafe { (read_volatile(HOST_SCL_GPIO_IDR) & HOST_SCL_MASK) == 0 }
    }

    fn sda_low(&mut self) -> bool {
        // SAFETY: GPIO IDR is read-only.
        unsafe { (read_volatile(HOST_SDA_GPIO_IDR) & HOST_SDA_MASK) == 0 }
    }

    fn recover(&mut self) {
        recover_i2c_target(self.node_addr);
    }

    fn reset_and_reinit(&mut self) {
        reset_i2c_bus();
        init_i2c_target(self.node_addr);
    }

    fn feed_watchdog(&mut self) {
        iwdg_feed();
    }

    fn comm_led(&mut self, on: bool) {
        comm_led_set(on);
    }

    fn universal_led(&mut self, on: bool) {
        universal_led_set(on);
    }

    fn prepare_for_jump(&mut self) {
        all_leds_off();
        // Tier 1 -> BareFOC address handoff: REQUEST_APP is accepted by BareFOC
        // but does NOT request bootloader re-entry on the next reset.
        write_app_handoff_mailbox(self.node_addr, SoftResetMailbox::BUS_TYPE_I2C);
        // Disarm the pump + mask its NVIC lines before dropping the
        // peripheral (the arch layer masks all NVIC enables again at jump,
        // but a pending EV/ER vector must not move bytes in between).
        pump_set_active(false);
        nvic_disable(I2C_EV_IRQ);
        nvic_disable(I2C_ER_IRQ);
        // SAFETY: the I2C_CR1 register is mapped and the two GPIO pins are
        // owned by this bootloader; dropping to analog releases the bus.
        unsafe {
            write_volatile(I2C_CR1, 0);
            set_pin_analog(HOST_SCL_PORT, HOST_SCL_PIN);
            set_pin_analog(HOST_SDA_PORT, HOST_SDA_PIN);
        }
    }

    fn spin_delay(&mut self) {
        for _ in 0..100_000 {
            cortex_m::asm::nop();
        }
    }
}

#[cfg(any(host_uart, host_uart_multibus))]
const USART1_BASE: u32 = 0x4001_3800;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_CR1: *mut u32 = USART1_BASE as *mut u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_CR2: *mut u32 = (USART1_BASE + 0x04) as *mut u32;
#[cfg(host_uart_multibus)]
const USART_CR3: *mut u32 = (USART1_BASE + 0x08) as *mut u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_BRR: *mut u32 = (USART1_BASE + 0x0C) as *mut u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_ISR: *const u32 = (USART1_BASE + 0x1C) as *const u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_ICR: *mut u32 = (USART1_BASE + 0x20) as *mut u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_RDR: *const u32 = (USART1_BASE + 0x24) as *const u32;
#[cfg(any(host_uart, host_uart_multibus))]
const USART_TDR: *mut u32 = (USART1_BASE + 0x28) as *mut u32;

#[cfg(host_uart)]
struct UartTransport {
    rx_buf: [u8; 256],
    rx_len: usize,
    comm_pulse_ms: u16,
    iwdg_active: bool,
    idle_ms: u32,
}

#[cfg(host_uart)]
impl UartTransport {
    fn new(iwdg_active: bool) -> Self {
        // SAFETY: RCC/GPIOB/USART1 are mapped; `HOST_SCL` is TX (`PB6`), `HOST_SDA` is RX (`PB7`), `HOST_AF` = 7.
        unsafe {
            configure_af_pin(HOST_SCL_PORT, HOST_SCL_PIN, HOST_AF);
            configure_af_pin(HOST_SDA_PORT, HOST_SDA_PIN, HOST_AF);
            write_volatile(USART_CR1, 0);
            write_volatile(USART_CR2, 0);
            let brr = (SYSCLK_HZ / HOST_BITRATE.max(1)).max(16);
            write_volatile(USART_BRR, brr);
            write_volatile(USART_ICR, 0xFFFF_FFFF);
            write_volatile(USART_CR1, (1 << 0) | (1 << 2) | (1 << 3)); // UE | RE | TE
        }
        Self {
            rx_buf: [0; 256],
            rx_len: 0,
            comm_pulse_ms: 0,
            iwdg_active,
            idle_ms: 0,
        }
    }
}

#[cfg(host_uart)]
impl BusTransport for UartTransport {
    fn has_activity(&mut self) -> bool {
        false
    }

    fn on_tick_1ms(&mut self) {
        if self.comm_pulse_ms > 0 {
            self.comm_pulse_ms -= 1;
            if self.comm_pulse_ms == 0 {
                comm_led_set(false);
            }
        }
        // D-UART: partial-frame idle resync. If no byte for 50 ms, drop any
        // half-received frame so a dead host cannot wedge the parser.
        self.idle_ms = self.idle_ms.saturating_add(1);
        if self.idle_ms >= 50 && self.rx_len > 0 {
            self.rx_len = 0;
        }
    }

    fn poll_rx(&mut self, buf: &mut [u8]) -> PollEvent {
        // SAFETY: USART1 status/data registers are mapped.
        unsafe {
            let isr = read_volatile(USART_ISR);
            let errs = isr & 0x0F; // PE | FE | NE | ORE
            if errs != 0 {
                write_volatile(USART_ICR, errs);
                // D-UART: framing error -> drop partial frame, resync.
                self.rx_len = 0;
            }
            while (read_volatile(USART_ISR) & (1 << 5)) != 0 {
                let b = (read_volatile(USART_RDR) & 0xFF) as u8;
                self.idle_ms = 0; // any byte resets the idle resync timer
                if self.rx_len < self.rx_buf.len() {
                    self.rx_buf[self.rx_len] = b;
                    self.rx_len += 1;
                } else {
                    self.rx_len = 0;
                    self.rx_buf[0] = b;
                    self.rx_len = 1;
                }
                if self.iwdg_active {
                    iwdg_feed();
                }
            }
        }
        if self.rx_len == 0 {
            return PollEvent::None;
        }
        match bareboot_protocol::scan(&self.rx_buf[..self.rx_len]) {
            bareboot_protocol::FrameParse::Complete { frame_len, .. } => {
                let copy_len = frame_len.min(buf.len());
                buf[..copy_len].copy_from_slice(&self.rx_buf[..copy_len]);
                let rem = self.rx_len - frame_len;
                for i in 0..rem {
                    self.rx_buf[i] = self.rx_buf[frame_len + i];
                }
                self.rx_len = rem;
                PollEvent::Frame(copy_len)
            }
            bareboot_protocol::FrameParse::Invalid { drop } => {
                let drop_n = drop.min(self.rx_len);
                let rem = self.rx_len - drop_n;
                for i in 0..rem {
                    self.rx_buf[i] = self.rx_buf[drop_n + i];
                }
                self.rx_len = rem;
                PollEvent::None
            }
            bareboot_protocol::FrameParse::NeedMore => PollEvent::None,
        }
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), CoreError> {
        self.comm_pulse_ms = 50;
        comm_led_set(true);
        for &b in frame {
            // SAFETY: USART1_ISR/TDR are mapped.
            unsafe {
                let mut spins = 0u32;
                while (read_volatile(USART_ISR) & (1 << 7)) == 0 && spins < 200_000 {
                    spins += 1;
                }
                write_volatile(USART_TDR, b as u32);
            }
            if self.iwdg_active {
                iwdg_feed();
            }
        }
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        // SAFETY: USART_ISR is read-only status.
        unsafe { (read_volatile(USART_ISR) & (1 << 6)) != 0 }
    }

    fn wait_tx_drain(&mut self) {
        let mut spins = 0u32;
        // SAFETY: USART_ISR is read-only status.
        while unsafe { (read_volatile(USART_ISR) & (1 << 6)) == 0 } && spins < 500_000 {
            if self.iwdg_active {
                iwdg_feed();
            }
            spins += 1;
        }
    }

    fn prepare_for_jump(&mut self) {
        self.wait_tx_drain();
        all_leds_off();
        write_app_handoff_mailbox(0, SoftResetMailbox::BUS_TYPE_UART);
        // SAFETY: disable USART1 and release pins to analog before jumping to app.
        unsafe {
            write_volatile(USART_CR1, 0);
            set_pin_analog(HOST_SCL_PORT, HOST_SCL_PIN);
            set_pin_analog(HOST_SDA_PORT, HOST_SDA_PIN);
        }
    }
}


// ================= UART Multibus transport (cfg host_uart_multibus) =================
//
// Split two-wire profile (`protocol: uart-multibus`, task 1.5): DOWN is the
// USART RX pin (host TX -> node), UP is the USART TX pin (node -> host,
// shared) switched between floating input / open-drain AF / push-pull AF by
// GPIO MODER/OTYPER/OSPEEDR writes. Boot baud is always 115200 (discovery
// tier); the operating tier is raised per-session via channel-0 SET_BAUD.
// Electrical rules (180 ohm/node, host pull-up, floating-only RxIdle) and
// the guarded dual-mode receiver live in `bareboot-framing`; see
// `reports/uart_multibus_transport_assessment.md` sections 2-5.
//
// CR2.SWAP note: SWAP exchanges the peripheral TX/RX pin positions in
// silicon. This HAL never sets SWAP and names the physical DOWN/UP pins in
// cfg, so GPIO mode switching always targets the physical UP pin. Bench
// verification of the SWAP interaction is task 2.3 (deferred with hardware
// testing); if a board routes the pins the other way, cfg down_pin/up_pin
// must name the physical pins accordingly rather than relying on SWAP.
#[cfg(host_uart_multibus)]
use bareboot_framing::{BusDriveMode, MultibusNodeState, UartMultibusHal, UartMultibusTransport};

#[cfg(host_uart_multibus)]
fn uart_multibus_set_up_mode(mode: BusDriveMode) {
    let gpio_base = GPIOA_BASE + ((HOST_UP_PORT as u32) - ('A' as u32)) * 0x0400;
    let moder = (gpio_base + 0x00) as *mut u32;
    let otyper = (gpio_base + 0x04) as *mut u32;
    let ospeedr = (gpio_base + 0x08) as *mut u32;
    let pupdr = (gpio_base + 0x0C) as *mut u32;
    let afr = (gpio_base + if HOST_UP_PIN < 8 { 0x20 } else { 0x24 }) as *mut u32;
    let shift2 = (HOST_UP_PIN as u32) * 2;
    let shift4 = ((HOST_UP_PIN % 8) as u32) * 4;
    // SAFETY: `moder`/`otyper`/`ospeedr`/`pupdr`/`afr` are registers of the
    // UP pin's GPIO port, clock-enabled in `init_clocks_and_pins`; every
    // read-modify-write touches only this pin's field. PUPDR is always
    // cleared for UP: the internal pull-up must stay OFF in all modes
    // (parallel internal pull-ups collapse the shared VOL).
    unsafe {
        write_volatile(pupdr, read_volatile(pupdr) & !(0x03 << shift2));
        match mode {
            #[cfg(uart_wire_single_hdsel)]
            BusDriveMode::RxIdle => {
                // Single-wire HDSEL: keep pin connected to USART AF in
                // open-drain mode so idle-HIGH releases the bus (Hi-Z) while
                // RX stays wired internally to the pin.
                write_volatile(afr, (read_volatile(afr) & !(0x0F << shift4)) | ((HOST_AF as u32) << shift4));
                write_volatile(otyper, read_volatile(otyper) | (1u32 << HOST_UP_PIN));
                write_volatile(ospeedr, (read_volatile(ospeedr) & !(0x03 << shift2)) | (0x01 << shift2));
                write_volatile(moder, (read_volatile(moder) & !(0x03 << shift2)) | (0x02 << shift2));
            }
            #[cfg(not(uart_wire_single_hdsel))]
            BusDriveMode::RxIdle => {
                // Floating input: MODER=00, push-pull output stage off.
                write_volatile(moder, read_volatile(moder) & !(0x03 << shift2));
                write_volatile(otyper, read_volatile(otyper) & !(1u32 << HOST_UP_PIN));
            }
            BusDriveMode::TxOpenDrain => {
                // AF + open-drain, medium slew (discovery replies only).
                write_volatile(afr, (read_volatile(afr) & !(0x0F << shift4)) | ((HOST_AF as u32) << shift4));
                write_volatile(otyper, read_volatile(otyper) | (1u32 << HOST_UP_PIN));
                write_volatile(ospeedr, (read_volatile(ospeedr) & !(0x03 << shift2)) | (0x01 << shift2));
                write_volatile(moder, (read_volatile(moder) & !(0x03 << shift2)) | (0x02 << shift2));
            }
            BusDriveMode::TxPushPull => {
                // AF + push-pull, medium slew (never very-high: ringing).
                write_volatile(afr, (read_volatile(afr) & !(0x0F << shift4)) | ((HOST_AF as u32) << shift4));
                write_volatile(otyper, read_volatile(otyper) & !(1u32 << HOST_UP_PIN));
                write_volatile(ospeedr, (read_volatile(ospeedr) & !(0x03 << shift2)) | (0x01 << shift2));
                write_volatile(moder, (read_volatile(moder) & !(0x03 << shift2)) | (0x02 << shift2));
            }
        }
    }
}

#[cfg(host_uart_multibus)]
const RX_RING_CAP: usize = 1024;
#[cfg(host_uart_multibus)]
static mut RX_RING_BUF: [u8; RX_RING_CAP] = [0u8; RX_RING_CAP];
#[cfg(host_uart_multibus)]
static RX_RING_HEAD: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[cfg(host_uart_multibus)]
static RX_RING_TAIL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(host_uart_multibus)]
#[inline(always)]
fn rx_ring_push(byte: u8) {
    use core::sync::atomic::Ordering;
    let head = RX_RING_HEAD.load(Ordering::Relaxed);
    let next = (head + 1) & (RX_RING_CAP - 1);
    if next != RX_RING_TAIL.load(Ordering::Acquire) {
        // SAFETY: single producer (USART1 ISR); consumer only reads strictly before HEAD.
        unsafe {
            let base = core::ptr::addr_of_mut!(RX_RING_BUF) as *mut u8;
            write_volatile(base.add(head), byte);
        }
        RX_RING_HEAD.store(next, Ordering::Release);
    }
}

#[cfg(host_uart_multibus)]
#[inline(always)]
fn rx_ring_pop() -> Option<u8> {
    use core::sync::atomic::Ordering;
    let tail = RX_RING_TAIL.load(Ordering::Relaxed);
    if tail == RX_RING_HEAD.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: single consumer (main loop); producer never overwrites slot at TAIL.
    let byte = unsafe {
        let base = core::ptr::addr_of!(RX_RING_BUF) as *const u8;
        read_volatile(base.add(tail))
    };
    RX_RING_TAIL.store((tail + 1) & (RX_RING_CAP - 1), Ordering::Release);
    Some(byte)
}

#[cfg(host_uart_multibus)]
#[inline(always)]
fn rx_ring_clear() {
    use core::sync::atomic::Ordering;
    let head = RX_RING_HEAD.load(Ordering::Acquire);
    RX_RING_TAIL.store(head, Ordering::Release);
}

#[cfg(host_uart_multibus)]
fn usart1_rx_isr() {
    // SAFETY: USART1 ISR/ICR/RDR are mapped; clear sticky errors and drain RDR
    // into the lock-free SPSC ring buffer (bounded to 32 bytes per entry).
    unsafe {
        let mut spins = 0u32;
        loop {
            let isr = read_volatile(USART_ISR);
            let errs = isr & 0x0F; // PE | FE | NE | ORE
            if errs != 0 {
                write_volatile(USART_ICR, errs);
            }
            if (isr & (1 << 5)) != 0 && spins < 32 {
                let b = (read_volatile(USART_RDR) & 0xFF) as u8;
                rx_ring_push(b);
                spins += 1;
            } else {
                break;
            }
        }
    }
}

#[cfg(host_uart_multibus)]
#[inline(always)]
fn usart1_brr_rounded(baud: u32) -> u32 {
    let b = baud.max(1200);
    ((SYSCLK_HZ + b / 2) / b).max(16)
}

#[cfg(host_uart_multibus)]
struct H5UartMultibusHal {
    iwdg_active: bool,
}

#[cfg(host_uart_multibus)]
impl H5UartMultibusHal {
    fn new(iwdg_active: bool) -> Self {
        rx_ring_clear();
        // SAFETY: RCC/GPIO/USART1 are mapped and clock-enabled. In split
        // two-wire mode, DOWN is the USART RX pin (host TX -> node) and UP
        // starts floating (RxIdle). In single-wire HDSEL mode, only the TX
        // pin (data_pin, e.g. PB6) is configured and USART_CR3.HDSEL is set,
        // leaving the RX pin (e.g. PB7) untouched. CR2 is written 0, leaving
        // the SWAP bit clear (see section note).
        unsafe {
            #[cfg(not(uart_wire_single_hdsel))]
            configure_af_pin(HOST_DOWN_PORT, HOST_DOWN_PIN, HOST_AF);
            write_volatile(USART_CR1, 0);
            write_volatile(USART_CR2, 0);
            #[cfg(uart_wire_single_hdsel)]
            write_volatile(USART_CR3, 1 << 3); // HDSEL = 1 (single-wire half-duplex on TX pin)
            #[cfg(not(uart_wire_single_hdsel))]
            write_volatile(USART_CR3, 0);
            let brr = usart1_brr_rounded(bareboot_protocol::multibus::BOOT_BAUD);
            write_volatile(USART_BRR, brr);
            write_volatile(USART_ICR, 0xFFFF_FFFF);
            write_volatile(USART_CR1, (1 << 0) | (1 << 2) | (1 << 3) | (1 << 5)); // UE | RE | TE | RXNEIE
            write_volatile(
                NVIC_ISER.add((USART1_IRQ / 32) as usize),
                1u32 << (USART1_IRQ % 32),
            );
        }
        uart_multibus_set_up_mode(BusDriveMode::RxIdle);
        Self { iwdg_active }
    }
}

#[cfg(host_uart_multibus)]
impl UartMultibusHal for H5UartMultibusHal {
    fn set_tx_mode(&mut self, mode: BusDriveMode) {
        uart_multibus_set_up_mode(mode);
    }

    fn set_baud(&mut self, baud: u32) {
        // SAFETY: USART1 BRR is only written while UE is cleared, per the
        // STM32H5 USART programming model; CR1's other bits are preserved.
        unsafe {
            let cr1 = read_volatile(USART_CR1);
            write_volatile(USART_CR1, cr1 & !1);
            let brr = usart1_brr_rounded(baud);
            write_volatile(USART_BRR, brr);
            write_volatile(USART_CR1, cr1 | 1);
        }
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        let b = rx_ring_pop();
        if b.is_some() && self.iwdg_active {
            iwdg_feed();
        }
        b
    }

    fn write_byte_blocking(&mut self, byte: u8) {
        // SAFETY: USART_ISR/TDR are mapped; TDR written only after TXE.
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
        // Poll TC (transmission complete), never TXE, before tri-stating UP.
        // SAFETY: USART_ISR is a read-only status register.
        let mut spins = 0u32;
        while unsafe { (read_volatile(USART_ISR) & (1 << 6)) == 0 } && spins < 500_000 {
            if self.iwdg_active {
                iwdg_feed();
            }
            spins += 1;
        }
    }

    fn clear_rx_errors(&mut self) {
        // SAFETY: USART_ICR sticky-error bits are write-1-to-clear at the
        // same bit positions as in USART_ISR.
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
        // SAFETY: Drain RDR while RXNE (bit 5) is set and clear the SPSC ring
        // buffer to discard any single-wire echo bytes.
        unsafe {
            let mut spins = 0u32;
            while (read_volatile(USART_ISR) & (1 << 5)) != 0 && spins < 64 {
                let _ = read_volatile(USART_RDR);
                spins += 1;
            }
        }
        rx_ring_clear();
    }

    fn persist_session_addr(&mut self, _addr: u8) {
        // Commissioning-only slot writes are patched into the .bin before
        // SWD programming (`flash_bareboot_swd.py --addr`, the existing
        // BBADDR01 flow): the slot lives in sector 0, which
        // `ensure_sector0_wrp_and_bor` leaves write-protected, so an
        // in-bootloader program attempt would be rejected by hardware.
        // The transport still records the request (`take_persist_request`)
        // and invokes this hook; a WRP-aware in-place update is bench work.
    }
}

/// Bootloader-side wrapper: framing transport + comm-LED pulse + the
/// `(addr, baud)` mailbox handoff and pin release at jump-to-app.
#[cfg(host_uart_multibus)]
struct UartMultibusBootTransport {
    inner: UartMultibusTransport<H5UartMultibusHal>,
    comm_pulse_ms: u16,
}

#[cfg(host_uart_multibus)]
impl UartMultibusBootTransport {
    fn new(node_addr: u8, node_uid: u64, iwdg_active: bool) -> Self {
        let inner = UartMultibusTransport::new(
            H5UartMultibusHal::new(iwdg_active),
            node_addr,
            node_uid,
            MultibusNodeState::Bootloader,
        );
        #[cfg(uart_wire_single_hdsel)]
        let inner = inner.with_echo_suppress(true);
        Self {
            inner,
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
        // Session handoff (task 3.1): mailbox (addr, baud), never flash.
        write_app_handoff_mailbox_uart_multibus(self.inner.own_addr(), self.inner.baud());
        // SAFETY: mask USART1 IRQ, disable USART1, and release DOWN/UP to
        // analog before jumping, so the app owns the pins and NVIC cleanly.
        unsafe {
            write_volatile(
                NVIC_ICER.add((USART1_IRQ / 32) as usize),
                1u32 << (USART1_IRQ % 32),
            );
            write_volatile(USART_CR1, 0);
            #[cfg(not(uart_wire_single_hdsel))]
            set_pin_analog(HOST_DOWN_PORT, HOST_DOWN_PIN);
            set_pin_analog(HOST_UP_PORT, HOST_UP_PIN);
        }
    }
}

// ================= USB CDC-ACM transport (cfg host_usb) =================
//
// Pure-sync USB: synopsys-usb-otg DWC2 FS driver + usb-device/usbd-serial,
// driven by the universal `UsbCdcTransport` in bareboot-framing. This section
// supplies only what is STM32H503-specific: the UsbPeripheral register block,
// the 48 MHz kernel clock (PLL1 from HSI64), pins, and jump-time teardown.
// References: RM0492 Rev 3 (RCC PLL1/CCIPR4, USB_DRD_FS), stm32-metapac
// `stm32h503kb` (USB @0x4001_6000, USBRAM @0x4001_6400, RCC USBEN/USBSEL).
#[cfg(host_usb)]
const USB_APB2ENR_USBEN: u32 = 1 << 22;

#[cfg(host_usb)]
fn usb_clock_init() {
    // PLL1: HSI64 /4 = 16 MHz ref (RGE=3) x24 = 384 MHz wide VCO, /8 = 48 MHz
    // on PLL1Q. RCC_PLL1CFGR @+0x28, RCC_PLL1DIVR @+0x34, RCC_PLL1FRACR @+0x38,
    // RCC_CR PLL1ON bit24 / PLL1RDY bit25, RCC_CCIPR4 USBSEL bits[5:4]=01 (PLL1_Q),
    // RCC_APB2ENR USBEN bit22. If lock times out (should not), USB simply never
    // enumerates — the bootloader state machine is unaffected (fail-safe).
    // SAFETY: RCC registers are mapped at RCC_BASE (non-secure alias); PLL
    // fields are only written while PLL1 is disabled (boot state).
    unsafe {
        let cr = RCC_BASE as *mut u32;
        let cfgr = (RCC_BASE + 0x028) as *mut u32;
        let divr = (RCC_BASE + 0x034) as *mut u32;
        let fracr = (RCC_BASE + 0x038) as *mut u32;
        write_volatile(fracr, 0);
        // DIVR: N field = 23 (x24), P = /2 field 1 (disabled), Q = /8 field 7, R = /2 field 1 (disabled)
        write_volatile(divr, 23 | (1 << 9) | (7 << 16) | (1 << 24));
        // CFGR: SRC=01 (HSI), RGE=3 (8..16 MHz), VCOSEL=0 (wide), M=4, PLL1QEN bit17
        write_volatile(cfgr, 0x01 | (3 << 2) | (4 << 8) | (1 << 17));
        write_volatile(cr, read_volatile(cr) | (1 << 24)); // PLL1ON
        let mut spins = 0u32;
        while (read_volatile(cr) & (1 << 25)) == 0 && spins < 1_000_000 {
            spins += 1;
        }
        let ccipr4 = (RCC_BASE + 0x0E4) as *mut u32;
        let v = read_volatile(ccipr4);
        write_volatile(ccipr4, (v & !(0x3 << 4)) | (1 << 4)); // USBSEL = PLL1_Q
        let enr = (RCC_BASE + 0x0A4) as *mut u32;
        write_volatile(enr, read_volatile(enr) | USB_APB2ENR_USBEN);
    }
}

#[cfg(host_usb)]
struct H503UsbPeripheral;

/// DWC2 register block for STM32H503 `USB_DRD_FS` (FS device). FIFO depth and
/// endpoint count mirror embassy-stm32's values for the same IP generation
/// at 0x4001_6000 (STM32U5: 320 words / 6 endpoints); verify on hardware P0.
#[cfg(host_usb)]
unsafe impl synopsys_usb_otg::UsbPeripheral for H503UsbPeripheral {
    const REGISTERS: *const () = 0x4001_6000 as *const ();
    const HIGH_SPEED: bool = false;
    const FIFO_DEPTH_WORDS: usize = 320;
    // CDC needs EP0 + bulk IN + bulk OUT + interrupt IN = 4 endpoints.
    const ENDPOINT_COUNT: usize = 4;

    fn enable() {
        // SAFETY: RCC APB2ENR USBEN gate for the DWC2 core.
        unsafe {
            let enr = (RCC_BASE + 0x0A4) as *mut u32;
            write_volatile(enr, read_volatile(enr) | USB_APB2ENR_USBEN);
        }
    }

    fn ahb_frequency_hz(&self) -> u32 {
        SYSCLK_HZ
    }
}

#[cfg(host_usb)]
struct H5UsbDevice {
    usb: usb_device::prelude::UsbDevice<'static, synopsys_usb_otg::UsbBus<H503UsbPeripheral>>,
    serial: usbd_serial::SerialPort<'static, synopsys_usb_otg::UsbBus<H503UsbPeripheral>>,
}

#[cfg(host_usb)]
type UsbTransport = bareboot_framing::UsbCdcTransport<H5UsbDevice>;

#[cfg(host_usb)]
impl H5UsbDevice {
    fn new() -> Self {
        // PA11 = DM, PA12 = DP, AF10 (USB_DRD_FS).
        configure_af_pin('A', 11, 10);
        configure_af_pin('A', 12, 10);
        static mut EP_MEMORY: [u32; 512] = [0; 512];
        static mut ALLOC: core::mem::MaybeUninit<
            usb_device::bus::UsbBusAllocator<synopsys_usb_otg::UsbBus<H503UsbPeripheral>>,
        > = core::mem::MaybeUninit::uninit();
        // SAFETY: single-threaded boot-time init; ALLOC is written exactly
        // once here and only referenced afterwards via the returned &'static.
        let alloc: &'static usb_device::bus::UsbBusAllocator<
            synopsys_usb_otg::UsbBus<H503UsbPeripheral>,
        > = unsafe {
            let ep = &mut *(&raw mut EP_MEMORY);
            (*(&raw mut ALLOC)).write(synopsys_usb_otg::UsbBus::new(H503UsbPeripheral, ep))
        };
        let serial = usbd_serial::SerialPort::new(alloc);
        // NOTE: no string descriptors in v1 (builder runtime generation costs
        // ~200 B flash); identity is via CONNECT payload / port path.
        let mut usb = usb_device::prelude::UsbDeviceBuilder::new(
            alloc,
            usb_device::prelude::UsbVidPid(0x1d50, 0x6177),
        )
        .build();
        Self { usb, serial }
    }
}

#[cfg(host_usb)]
impl bareboot_framing::UsbCdcDevice for H5UsbDevice {
    fn poll(&mut self) {
        self.usb.poll(&mut [&mut self.serial]);
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        self.serial.read(buf).unwrap_or(0)
    }

    fn write(&mut self, buf: &[u8]) -> usize {
        self.serial.write(buf).unwrap_or(0)
    }

    fn disconnect(&mut self) {
        // Hand off to the app: REQUEST_APP mailbox with BUS_TYPE_USB, drop
        // the pull-up (force_reset), assert the USB peripheral reset, and
        // release the pins so the app owns USB from a clean state.
        write_app_handoff_mailbox(0, SoftResetMailbox::BUS_TYPE_USB);
        // SAFETY: RCC APB2RSTR USB bit22 pulse + pin release (mapped regs).
        unsafe {
            let rstr = (RCC_BASE + 0x07C) as *mut u32;
            write_volatile(rstr, read_volatile(rstr) | (1 << 22));
            write_volatile(rstr, read_volatile(rstr) & !(1u32 << 22));
        }
    }
}

struct Stm32H5Platform {
    uid: [u8; 12],
    reset_reason: ResetReason,
    mailbox_req: bool,
    #[cfg(host_i3c)]
    transport: I3c2Transport,
    #[cfg(host_i2c)]
    transport: I2cTargetTransport,
    #[cfg(host_uart)]
    transport: UartTransport,
    #[cfg(host_uart_multibus)]
    transport: UartMultibusBootTransport,
    #[cfg(host_usb)]
    transport: UsbTransport,
    iwdg_active: bool,
    timer: SysTickTimer,
}

impl BootPlatform for Stm32H5Platform {
    type Flash = Stm32H5FlashRegion;
    type CommitFlash = Stm32H5FlashRegion;
    #[cfg(host_i3c)]
    type Transport = I3c2Transport;
    #[cfg(host_i2c)]
    type Transport = I2cTargetTransport;
    #[cfg(host_uart)]
    type Transport = UartTransport;
    #[cfg(host_uart_multibus)]
    type Transport = UartMultibusBootTransport;
    #[cfg(host_usb)]
    type Transport = UsbTransport;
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
            mcu_type: b"stm32h503kb",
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
        Some(LEGACY_COOKIE_ADDR as u32)
    }

    fn boot_loop_guard_addr(&self) -> Option<usize> {
        Some(BOOT_LOOP_GUARD_ADDR)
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
            Stm32H5FlashRegion {
                base: APP_BASE,
                end: APP_END,
            },
            Stm32H5FlashRegion {
                base: COMMIT_BASE,
                end: COMMIT_BASE + COMMIT_SIZE as u32,
            },
            self.transport,
            IwdgWatchdog(self.iwdg_active),
            self.timer,
        )
    }
}

fn read_mailbox_request(fallback_addr: u8) -> (bool, u8) {
    let stack_cookie = check_and_clear_bootloader_request(BOOT_LOOP_GUARD_ADDR);
    let mb_ptr = MAILBOX_ADDR as *const SoftResetMailbox;
    let mb = unsafe { read_volatile(mb_ptr) };
    if mb.is_valid() {
        let req = mb.magic == REQUEST_BOOTLOADER;
        let addr = if (0x08..=0x77).contains(&mb.dynamic_node_id) {
            mb.dynamic_node_id
        } else {
            fallback_addr
        };
        unsafe {
            write_volatile(MAILBOX_ADDR as *mut u64, 0);
        }
        return (req || stack_cookie, addr);
    }
    let legacy = check_and_clear_bootloader_request(LEGACY_COOKIE_ADDR);
    (legacy || stack_cookie, fallback_addr)
}

#[cfg(host_i3c)]
unsafe fn reset_i3c2_bus() {
    unsafe {
        write_volatile(I3C2_CFGR, 0);
        let rstr = read_volatile(RCC_I3C_RSTR);
        write_volatile(RCC_I3C_RSTR, rstr | I3C_RCC_MASK);
        for _ in 0..8 {
            cortex_m::asm::nop();
        }
        write_volatile(RCC_I3C_RSTR, rstr & !I3C_RCC_MASK);
    }
}

#[inline(always)]
fn led_set(cfg: Option<(char, u8, bool)>, led_on: bool) {
    if let Some((port, pin, active_low)) = cfg {
        let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
        let bsrr = (gpio_base + 0x18) as *mut u32;
        let drive_high = led_on ^ active_low;
        let val = if drive_high {
            1u32 << (pin as u32)
        } else {
            1u32 << ((pin as u32) + 16)
        };
        unsafe {
            write_volatile(bsrr, val);
        }
    }
}

#[inline(always)]
fn universal_led_set(led_on: bool) {
    led_set(UNIVERSAL_LED_CONFIG, led_on);
}

#[inline(always)]
fn power_led_set(led_on: bool) {
    led_set(POWER_LED_CONFIG, led_on);
}

#[inline(always)]
#[cfg(any(host_i2c, host_i3c, host_uart, host_uart_multibus))]
fn comm_led_set(led_on: bool) {
    led_set(COMM_LED_CONFIG, led_on);
}

#[inline(always)]
#[cfg(any(host_i2c, host_i3c, host_uart, host_uart_multibus))]
fn all_leds_off() {
    universal_led_set(false);
    power_led_set(false);
    comm_led_set(false);
}

fn init_clocks_and_pins() {
    unsafe {
        // Enable FLASH, GPIO clocks (A/B + any port in INITIAL_SAFE_PINS + indicator LEDs), host I2C/I3C clock
        let mut gpio_clocks: u32 = 0x03; // GPIOA | GPIOB
        for sp in INITIAL_SAFE_PINS {
            if ('A'..='H').contains(&sp.port) {
                gpio_clocks |= 1u32 << ((sp.port as u32) - ('A' as u32));
            }
        }
        for cfg in [UNIVERSAL_LED_CONFIG, POWER_LED_CONFIG, COMM_LED_CONFIG] {
            if let Some((port, _, _)) = cfg {
                if ('A'..='H').contains(&port) {
                    gpio_clocks |= 1u32 << ((port as u32) - ('A' as u32));
                }
            }
        }
        if ('A'..='H').contains(&HOST_SCL_PORT) {
            gpio_clocks |= 1u32 << ((HOST_SCL_PORT as u32) - ('A' as u32));
        }
        if ('A'..='H').contains(&HOST_SDA_PORT) {
            gpio_clocks |= 1u32 << ((HOST_SDA_PORT as u32) - ('A' as u32));
        }
        write_volatile(RCC_AHB1ENR, read_volatile(RCC_AHB1ENR) | (1 << 8) | (1 << 31));
        write_volatile(RCC_AHB2ENR, read_volatile(RCC_AHB2ENR) | gpio_clocks);
        write_volatile(HOST_RCC_ENR, read_volatile(HOST_RCC_ENR) | HOST_RCC_MASK);
        let _ = read_volatile(HOST_RCC_ENR);

        // Apply configured safe pin states immediately on reset before peripheral init
        apply_safe_pins(INITIAL_SAFE_PINS, &mut |port, pin, mode| {
            if !('A'..='H').contains(&port) || pin > 15 {
                return;
            }
            let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
            let moder = gpio_base as *mut u32;
            let pupdr = (gpio_base + 0x0C) as *mut u32;
            let bsrr = (gpio_base + 0x18) as *mut u32;
            let shift = (pin as u32) * 2;
            let mask = 0x03u32 << shift;
            match mode {
                PinMode::OutputLow => {
                    write_volatile(bsrr, 1u32 << (pin as u32 + 16));
                    write_volatile(pupdr, read_volatile(pupdr) & !mask);
                    write_volatile(moder, (read_volatile(moder) & !mask) | (0x01 << shift));
                }
                PinMode::OutputHigh => {
                    write_volatile(bsrr, 1u32 << (pin as u32));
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
        });

        for cfg in [UNIVERSAL_LED_CONFIG, POWER_LED_CONFIG, COMM_LED_CONFIG] {
            if let Some((port, pin, active_low)) = cfg {
                if ('A'..='H').contains(&port) && pin <= 15 {
                    let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
                    let moder = gpio_base as *mut u32;
                    let pupdr = (gpio_base + 0x0C) as *mut u32;
                    let bsrr = (gpio_base + 0x18) as *mut u32;
                    let shift = (pin as u32) * 2;
                    let mask = 0x03u32 << shift;
                    // Drive inactive first, then configure as push-pull output
                    let inactive_val = if active_low {
                        1u32 << (pin as u32)
                    } else {
                        1u32 << ((pin as u32) + 16)
                    };
                    write_volatile(bsrr, inactive_val);
                    write_volatile(pupdr, read_volatile(pupdr) & !mask);
                    write_volatile(moder, (read_volatile(moder) & !mask) | (0x01 << shift));
                }
            }
        }
        power_led_set(true);
    }
}

fn set_pin_analog(port: char, pin: u8) {
    if !('A'..='H').contains(&port) || pin > 15 {
        return;
    }
    let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
    let moder = gpio_base as *mut u32;
    let shift2 = (pin as u32) * 2;
    unsafe {
        write_volatile(moder, read_volatile(moder) | (0x03 << shift2));
    }
}

fn configure_af_pin(port: char, pin: u8, af: u8) {
    if !('A'..='H').contains(&port) || pin > 15 {
        return;
    }
    let gpio_base = GPIOA_BASE + ((port as u32) - ('A' as u32)) * 0x0400;
    let moder = gpio_base as *mut u32;
    let otyper = (gpio_base + 0x04) as *mut u32;
    let ospeedr = (gpio_base + 0x08) as *mut u32;
    let pupdr = (gpio_base + 0x0C) as *mut u32;
    let afr = (gpio_base + if pin < 8 { 0x20 } else { 0x24 }) as *mut u32;
    let shift2 = (pin as u32) * 2;
    let shift4 = ((pin % 8) as u32) * 4;
    unsafe {
        write_volatile(moder, (read_volatile(moder) & !(0x03 << shift2)) | (0x02 << shift2));
        write_volatile(otyper, read_volatile(otyper) & !(1u32 << pin));
        write_volatile(ospeedr, read_volatile(ospeedr) | (0x03 << shift2));
        write_volatile(pupdr, (read_volatile(pupdr) & !(0x03 << shift2)) | (0x01 << shift2));
        write_volatile(afr, (read_volatile(afr) & !(0x0F << shift4)) | ((af as u32) << shift4));
    }
}

#[cfg(host_i3c)]
fn init_i3c2(static_addr: u8, uid_mix: u32) {
    unsafe {
        configure_af_pin(HOST_SCL_PORT, HOST_SCL_PIN, HOST_AF);
        configure_af_pin(HOST_SDA_PORT, HOST_SDA_PIN, HOST_AF);

        write_volatile(I3C2_CFGR, 0);
        write_volatile(I3C2_CFGR, (1 << 3) | (1 << 4)); // RSTPTRN | EXITPTRN
        write_volatile(I3C2_BCR, 0x06);
        write_volatile(I3C2_DCR, 0x63);
        let fold = uid_mix ^ (uid_mix >> 16);
        let fold = fold ^ (fold >> 8);
        let nibble = (fold ^ (fold >> 4)) & 0x0F;
        write_volatile(I3C2_EPIDR, (0x0104 << 17) | (nibble << 12));
        // Leave DAVAL=0 so ENTDAA assigns dynamic address cleanly
        write_volatile(I3C2_DEVR0, (static_addr as u32 & 0x7F) << 1);
        write_volatile(I3C2_MAXRLR, 128);
        write_volatile(I3C2_MAXWLR, 128);
        write_volatile(I3C2_TIMINGR0, 0x1818_0303);
        write_volatile(I3C2_TIMINGR1, (64 << 16) | 64);
        write_volatile(I3C2_TIMINGR2, 0);
        write_volatile(I3C2_CEVR, 0xFFFF_FFFF);
        write_volatile(I3C2_CFGR, read_volatile(I3C2_CFGR) | 1); // EN
    }
}

pub fn run() -> ! {
    let rsr = unsafe { read_volatile(RCC_RSR) };
    unsafe { write_volatile(RCC_RSR, rsr | RSR_RMVF) };
    let reset_reason = if (rsr & (RSR_IWDGRSTF | RSR_WWDGRSTF)) != 0 {
        ResetReason::Watchdog
    } else if (rsr & RSR_SFTRSTF) != 0 {
        ResetReason::Software
    } else {
        ResetReason::PowerOn
    };

    let uid_words = unsafe {
        [
            read_volatile(UID_BASE as *const u32),
            read_volatile((UID_BASE + 4) as *const u32),
            read_volatile((UID_BASE + 8) as *const u32),
        ]
    };
    let mut uid = [0u8; 12];
    for i in 0..3 {
        uid[i * 4..i * 4 + 4].copy_from_slice(&uid_words[i].to_le_bytes());
    }
    #[cfg(host_i3c)]
    let uid_mix = uid_words[0] ^ uid_words[1] ^ uid_words[2];
    // Patched flash slot wins; then compile-time default; then UID fallback.
    let fallback_addr = provisioned_static_addr(&uid_words);

    // UART Multibus stale-mailbox invalidation (task 3.1): on POR/BOR (the
    // RSR decode above maps unclassified resets to PowerOn) or watchdog
    // entry, any retained session handoff is void — the node comes up
    // discoverable at the 115200 boot baud. Software resets (app-requested
    // bootloader entry) keep the mailbox intact.
    #[cfg(host_uart_multibus)]
    if matches!(reset_reason, ResetReason::PowerOn | ResetReason::Watchdog) {
        // SAFETY: `MAILBOX_ADDR` is the aligned 32-byte cross-reset SRAM
        // mailbox slot reserved at RAM_END-32 by the partition layout; the
        // bootloader owns it during the boot window.
        unsafe {
            for i in 0..32 {
                write_volatile((MAILBOX_ADDR + i) as *mut u8, 0);
            }
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        }
    }

    let (mailbox_req, node_addr) = read_mailbox_request(fallback_addr);
    // `node_addr` is consumed by the I3C/I2C transports; the UART build has no
    // addressed transport, so silence the unused warning there.
    #[cfg(any(host_uart, host_usb))]
    let _ = node_addr;

    init_clocks_and_pins();
    #[cfg(host_usb)]
    usb_clock_init();
    // Lockout hardening: ALWAYS start the IWDG (was: only after a watchdog
    // reset already happened — a hung/corrupt app after plain power-on then
    // never triggered a watchdog reset, so the boot-loop guard could not
    // engage and the device stayed wedged on I2C). The app-side HAL expects
    // the watchdog configured by the bootloader/BSP and feeds it in its
    // runner loop (barefoc-hal Stm32Watchdog). Timeout ~2 s (see iwdg_start).
    iwdg_start();
    ensure_sector0_wrp_and_bor();

    let platform = Stm32H5Platform {
        uid,
        reset_reason,
        mailbox_req,
        #[cfg(host_i3c)]
        transport: I3c2Transport::new(node_addr, uid_mix, true),
        #[cfg(host_i2c)]
        transport: I2cTargetTransport::new(H5I2cHal::new(node_addr), true),
        #[cfg(host_uart)]
        transport: UartTransport::new(true),
        #[cfg(host_uart_multibus)]
        transport: UartMultibusBootTransport::new(
            node_addr,
            bareboot_protocol::multibus::node_uid_from_uid(&uid),
            true,
        ),
        #[cfg(host_usb)]
        transport: UsbTransport::new(H5UsbDevice::new(), 50),
        iwdg_active: true,
        timer: SysTickTimer::init(),
    };

    let mut runner = BootRunner::<Stm32H5Platform, PAGE_SIZE, COMMIT_SIZE, 16>::new(platform);
    runner.run()
}

// ================= Minimal mem routines (flash-size) =================
//
// Word-loop overrides for the compiler-rt mem functions. The stock
// compiler-builtins implementations cost ~1.3 KiB in this binary
// (memcpy 660 B + memmove 1,410 B in the USB build, plus __aeabi variants);
// these leaf loops cost ~200 B total. They are plain byte/word copies with
// no panic paths and are only called from the contexts the compiler would
// have used the builtins for in the first place.
//
// IMPORTANT (recursion trap): LLVM rewrites calls to `memcpy` into calls to
// `__aeabi_memcpy4`. A naive wrapper `__aeabi_memcpy4 { memcpy(..) }` therefore
// recurses infinitely (found by hardware step-trace, 2026-12-06: SP walked
// below SRAM). Fix: the AEABI memcpy/memmove symbols are assembler *aliases*
// of the single loop bodies, so any such rewrite lands in the loop itself.
// `memmove` may safely call `memcpy` for the forward case (the alias points
// at the loop body, which never calls back). memset needs real wrappers
// (AEABI arg order differs: (dst, n, byte)) delegating to a private impl —
// never to the public `memset` name, by the same trap.
//
// SAFETY (all functions below): pointers/lengths come from compiler-generated
// calls for slice copies/memsets whose validity the caller already
// guarantees; the loops stay within `n` bytes by construction. Overlapping
// ranges are only accessed via `memmove`, which copies in the safe direction.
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
        // SAFETY: `i < n` bound as above. Volatile prevents LLVM's
        // LoopIdiomRecognize from turning this tail loop into a recursive
        // `__aeabi_memcpy` call.
        unsafe { dst.add(i).write_volatile(src.add(i).read_volatile()) };
        i += 1;
    }
    dst
}

#[inline(never)]
#[unsafe(no_mangle)]
#[allow(suspicious_runtime_symbol_definitions)]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if (dst as usize) < (src as usize) {
        // SAFETY: forwarding to memcpy with caller-guaranteed validity;
        // forward copy is overlap-safe for dst < src.
        unsafe { memcpy(dst, src, n) }
    } else {
        let mut i = n;
        while i > 0 {
            i -= 1;
            // SAFETY: backwards copy keeps src[i] unread-until-copied.
            // Volatile prevents LLVM from rewriting this loop into a
            // recursive `__aeabi_memmove` call.
            unsafe { dst.add(i).write_volatile(src.add(i).read_volatile()) };
        }
        dst
    }
}

// AEABI aliases: same bodies, zero wrapper cost (see recursion trap above).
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
        // SAFETY: `i < n` bound. Volatile prevents LLVM's LoopIdiomRecognize
        // from rewriting this tail loop into a call to `__aeabi_memset`,
        // which infinitely recurses back into `memset_impl` when `n % 4 != 0`.
        unsafe { dst.add(i).write_volatile(v) };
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
#[allow(suspicious_runtime_symbol_definitions)]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    while i < n {
        // SAFETY: `i < n` bound.
        let (x, y) = unsafe { (a.add(i).read(), b.add(i).read()) };
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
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

//! Pure, host-testable boot-decision helpers for RP2040.
//!
//! Flash layout contract (XIP addresses):
//!   bootloader code: 0x10000000 .. 0x10007000 (28 KB including boot2)
//!   commit journal:  0x10007000 .. 0x10008000 (4 KB, last bootloader sector;
//!                    core `MonotonicCommitJournal` format — the former
//!                    RP-local `commit_state` codec was removed by the
//!                    platform unification; old records decode as invalid)
//!   app slot:        0x10008000 .. 0x10140000
//!
//! Runtime boot decisions now live in `bareboot_core::BootRunner`; these
//! helpers remain for host tests and layout constants.

/// XIP base of the bootloader itself.
pub const BOOTLOADER_XIP: u32 = 0x1000_0000;

/// XIP base of the dedicated commit-state flash sector (4 KB).
pub const COMMIT_STATE_XIP: u32 = 0x1000_7000;

/// XIP base of the single application slot.
pub const APP_BASE: u32 = 0x1000_8000;

/// End (exclusive) of the application slot.
pub const APP_END: u32 = 0x1014_0000;

/// Size of the application slot.
pub const APP_SIZE: u32 = APP_END - APP_BASE;

/// Lowest valid initial stack pointer of an application image.
pub const RAM_BASE: u32 = 0x2000_0000;

/// Highest valid initial stack pointer of an application image (264 KB SRAM).
pub const RAM_END: u32 = 0x2004_2000;

/// Highest valid reset PC (app base + 2 MB).
pub const PC_END: u32 = APP_BASE + 2 * 1024 * 1024;

/// Cookie value that requests indefinite recovery mode.
pub const COOKIE: u64 = bareboot_protocol::REQUEST_BOOTLOADER;

pub fn cookie_present(value: u64) -> bool {
    value == COOKIE
}

pub fn valid_app_vector(sp: u32, pc: u32) -> bool {
    (sp >= RAM_BASE && sp <= RAM_END)
        && (pc & 1 == 1)
        && (pc >= APP_BASE && pc < PC_END)
}

pub fn should_enter_recovery(cookie: u64, sp: u32, pc: u32, commit_valid: bool) -> bool {
    cookie_present(cookie) || !valid_app_vector(sp, pc) || !commit_valid
}

pub fn mailbox_from_initial_sp(initial_sp: u32) -> Option<usize> {
    if initial_sp >= RAM_BASE && initial_sp < RAM_END && (initial_sp & 7) == 0 {
        Some(initial_sp as usize)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_recognised() {
        assert!(cookie_present(COOKIE));
        assert!(!cookie_present(0));
    }

    #[test]
    fn app_vector_valid_bounds() {
        assert!(valid_app_vector(0x2000_0000, APP_BASE + 1));
        assert!(valid_app_vector(RAM_END, PC_END - 1));
        assert!(!valid_app_vector(RAM_END + 1, APP_BASE + 1));
    }

    #[test]
    fn recovery_decision_matrix() {
        let sp = 0x2000_4000;
        let pc = APP_BASE + 1;
        assert!(!should_enter_recovery(0, sp, pc, true));
        assert!(should_enter_recovery(COOKIE, sp, pc, true));
        assert!(should_enter_recovery(0, sp, pc, false));
    }
}

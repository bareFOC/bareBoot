//! Declarative BareBoot flash/SRAM partition definition.
//!
//! One `[memory]` definition per board derives the universal layout:
//!
//! ```text
//! Flash: [ bootloader ][ commit journal (1 sector) ][ application ][ reserve ]
//! SRAM:  [ ......... application / stack ......... ][ guard 16 B ][ mailbox 32 B ]
//! ```

//! `reserve_size` is **required** (0 allowed): silently defaulting it
//! hid 12.5 % of a 128 KiB flash on STM32H503 and caused the STM32/PY32
/// reserve drift this crate exists to prevent. All region sizes must be
/// sector multiples; derivation fails otherwise.

/// Declarative partition input (one board).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryConfig {
    /// Flash base address (also the bootloader vector-table base).
    pub flash_base: u32,
    /// Total flash size in bytes.
    pub flash_size: u32,
    /// Erase-sector size; every region size must be a multiple.
    pub sector_size: u32,
    /// Bootloader slot size (multiple of `sector_size`).
    pub bootloader_size: u32,
    /// App-owned reserve above the application slot (multiple of
    /// `sector_size`; may be 0). Explicitly required — never defaulted.
    pub reserve_size: u32,
    /// SRAM base address.
    pub ram_base: u32,
    /// Total SRAM size in bytes (physical).
    pub ram_size: u32,
}

/// Derived layout addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerivedLayout {
    /// Application slot base (link address of the app vector table).
    pub app_base: u32,
    /// Application slot end (exclusive); no app write at/above this.
    pub app_end: u32,
    /// Application slot size.
    pub app_size: u32,
    /// Commit-journal base (one sector, immediately after the bootloader).
    pub commit_base: u32,
    /// Commit-journal size (always exactly one sector).
    pub commit_size: u32,
    /// Boot-loop-guard address (`RAM_END − 48`).
    pub guard_addr: u32,
    /// Soft-reset mailbox address (`RAM_END − 32`).
    pub mailbox_addr: u32,
    /// Highest usable stack address (the guard record).
    pub stack_top: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionError {
    /// `reserve_size` was not present in the definition.
    MissingReserveSize,
    /// A size field is not a multiple of `sector_size`.
    NotSectorMultiple { field: &'static str },
    /// Derived application slot is empty (or flash is over-committed).
    ZeroAppSize,
    /// SRAM is too small for the 48-byte guard+mailbox reservation.
    RamTooSmall,
    /// A numeric field failed to parse.
    Parse { field: &'static str },
}

impl core::fmt::Display for PartitionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PartitionError::MissingReserveSize => {
                write!(f, "[memory] reserve_size is required (explicit, may be 0)")
            }
            PartitionError::NotSectorMultiple { field } => {
                write!(f, "[memory] {field} must be a multiple of sector_size")
            }
            PartitionError::ZeroAppSize => write!(f, "derived app_size is zero (flash over-committed)"),
            PartitionError::RamTooSmall => write!(f, "ram_size must leave room for guard+mailbox (48 B)"),
            PartitionError::Parse { field } => write!(f, "[memory] {field} failed to parse as a number"),
        }
    }
}

impl MemoryConfig {
    /// Physical RAM end (exclusive).
    pub fn ram_end(&self) -> u32 {
        self.ram_base.wrapping_add(self.ram_size)
    }

    /// Flash end (exclusive).
    pub fn flash_end(&self) -> u32 {
        self.flash_base.wrapping_add(self.flash_size)
    }
}

/// Derives the universal layout and validates it.
/// Commit journal is exactly one sector, placed between bootloader and app.
pub fn derive(cfg: &MemoryConfig) -> Result<DerivedLayout, PartitionError> {
    if cfg.sector_size == 0 {
        return Err(PartitionError::NotSectorMultiple { field: "sector_size" });
    }
    for (field, v) in [
        ("bootloader_size", cfg.bootloader_size),
        ("reserve_size", cfg.reserve_size),
        ("flash_size", cfg.flash_size),
    ] {
        if v % cfg.sector_size != 0 {
            return Err(PartitionError::NotSectorMultiple { field });
        }
    }
    if cfg.ram_size < 48 {
        return Err(PartitionError::RamTooSmall);
    }
    let commit_size = cfg.sector_size;
    let commit_base = cfg
        .flash_base
        .checked_add(cfg.bootloader_size)
        .ok_or(PartitionError::ZeroAppSize)?;
    let app_base = commit_base
        .checked_add(commit_size)
        .ok_or(PartitionError::ZeroAppSize)?;
    let app_end = cfg
        .flash_end()
        .checked_sub(cfg.reserve_size)
        .ok_or(PartitionError::ZeroAppSize)?;
    let app_size = app_end
        .checked_sub(app_base)
        .filter(|&s| s > 0)
        .ok_or(PartitionError::ZeroAppSize)?;
    let ram_end = cfg.ram_end();
    Ok(DerivedLayout {
        app_base,
        app_end,
        app_size,
        commit_base,
        commit_size,
        guard_addr: ram_end - 48,
        mailbox_addr: ram_end - 32,
        stack_top: ram_end - 48,
    })
}

fn parse_num(v: &str) -> Option<u32> {
    let v = v.trim().trim_matches('"');
    if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        u32::from_str_radix(hex.split('_').collect::<String>().as_str(), 16).ok()
    } else {
        v.split('_').collect::<String>().parse::<u32>().ok()
    }
}

/// Parses the `[memory]` section of an INI/TOML-style board cfg
/// (`key: value` or `key = value`). Recognized keys:
/// `flash_origin`/`flash_base`, `flash_size`, `sector_size`/`page_size`,
/// `bootloader_size`, `reserve_size` (required; legacy `nvm_size` is
/// rejected implicitly by absence), `ram_origin`/`ram_base`, `ram_size`.
pub fn parse_memory_section(cfg_text: &str) -> Result<MemoryConfig, PartitionError> {
    let mut flash_base: Option<u32> = None;
    let mut flash_size: Option<u32> = None;
    let mut sector_size: Option<u32> = None;
    let mut bootloader_size: Option<u32> = None;
    let mut reserve_size: Option<u32> = None;
    let mut ram_base: Option<u32> = None;
    let mut ram_size: Option<u32> = None;
    let mut in_memory = false;

    for raw in cfg_text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if let Some(end) = line.find(']') {
                in_memory = line[1..end].trim().replace(' ', ".") == "memory";
            }
            continue;
        }
        if !in_memory {
            continue;
        }
        let Some((k, v)) = line.split_once('=').or_else(|| line.split_once(':')) else {
            continue;
        };
        let key = k.trim();
        let num = |field: &'static str| -> Result<Option<u32>, PartitionError> {
            match parse_num(v) {
                Some(n) => Ok(Some(n)),
                None => Err(PartitionError::Parse { field }),
            }
        };
        match key {
            "flash_origin" | "flash_base" => flash_base = num("flash_base")?,
            "flash_size" => flash_size = num("flash_size")?,
            "sector_size" | "page_size" => sector_size = num("sector_size")?,
            "bootloader_size" => bootloader_size = num("bootloader_size")?,
            "reserve_size" => reserve_size = num("reserve_size")?,
            "ram_origin" | "ram_base" => ram_base = num("ram_base")?,
            "ram_size" => ram_size = num("ram_size")?,
            _ => {}
        }
    }

    let reserve_size = reserve_size.ok_or(PartitionError::MissingReserveSize)?;
    Ok(MemoryConfig {
        flash_base: flash_base.unwrap_or(0x0800_0000),
        flash_size: flash_size.unwrap_or(0),
        sector_size: sector_size.unwrap_or(4096),
        bootloader_size: bootloader_size.unwrap_or(0),
        reserve_size,
        ram_base: ram_base.unwrap_or(0x2000_0000),
        ram_size: ram_size.unwrap_or(0),
    })
}

/// Emits a GNU-ld `memory.x` for the bootloader image: FLASH covers only
/// the bootloader slot; RAM ends below the guard/mailbox reservation.
pub fn emit_memory_x(cfg: &MemoryConfig, d: &DerivedLayout) -> String {
    format!(
        "/* Memory layout generated by bareboot-partition */\n\
         MEMORY\n\
         {{\n  \
             FLASH : ORIGIN = 0x{flash_base:08X}, LENGTH = {bootloader_size}\n  \
             RAM   : ORIGIN = 0x{ram_base:08X}, LENGTH = {ram_usable}\n\
         }}\n\
         _stack_start = 0x{stack_top:08X};\n",
        flash_base = cfg.flash_base,
        bootloader_size = cfg.bootloader_size,
        ram_base = cfg.ram_base,
        ram_usable = cfg.ram_size - 48,
        stack_top = d.stack_top,
    )
}

/// Emits Rust address constants for bootloader and application builds.
pub fn emit_consts(cfg: &MemoryConfig, d: &DerivedLayout) -> String {
    format!(
        "pub const APP_BASE: u32 = 0x{:08X};\n\
         pub const APP_END: u32 = 0x{:08X};\n\
         pub const COMMIT_BASE: u32 = 0x{:08X};\n\
         pub const COMMIT_SIZE: usize = {};\n\
         pub const RAM_START: u32 = 0x{:08X};\n\
         pub const RAM_END: u32 = 0x{:08X};\n\
         pub const MAILBOX_ADDR: u32 = 0x{:08X};\n\
         pub const GUARD_ADDR: u32 = 0x{:08X};\n",
        d.app_base, d.app_end, d.commit_base, d.commit_size, cfg.ram_base, cfg.ram_end(),
        d.mailbox_addr, d.guard_addr,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stm32h503() -> MemoryConfig {
        MemoryConfig {
            flash_base: 0x0800_0000,
            flash_size: 131_072,
            sector_size: 8_192,
            bootloader_size: 16_384,
            reserve_size: 16_384,
            ram_base: 0x2000_0000,
            ram_size: 32_768,
        }
    }

    #[test]
    fn stm32h503_golden_layout() {
        let d = derive(&stm32h503()).unwrap();
        assert_eq!(d.commit_base, 0x0800_4000);
        assert_eq!(d.commit_size, 8_192);
        assert_eq!(d.app_base, 0x0800_6000);
        assert_eq!(d.app_end, 0x0801_C000);
        assert_eq!(d.app_size, 90_112);
        assert_eq!(d.guard_addr, 0x2000_7FD0);
        assert_eq!(d.mailbox_addr, 0x2000_7FE0);
        assert_eq!(d.stack_top, 0x2000_7FD0);
    }

    #[test]
    fn flash_growth_only_moves_app_end() {
        let mut big = stm32h503();
        big.flash_size = 262_144;
        let d = derive(&big).unwrap();
        assert_eq!(d.commit_base, 0x0800_4000);
        assert_eq!(d.app_base, 0x0800_6000);
        assert_eq!(d.app_end, 0x0803_C000);
    }

    #[test]
    fn missing_reserve_is_rejected() {
        let text = "[memory]\nflash_size: 131072\nreserve_size_missing: 1\n";
        assert_eq!(parse_memory_section(text), Err(PartitionError::MissingReserveSize));
    }

    #[test]
    fn non_sector_multiple_rejected() {
        let mut c = stm32h503();
        c.bootloader_size = 1000;
        assert_eq!(
            derive(&c),
            Err(PartitionError::NotSectorMultiple { field: "bootloader_size" })
        );
    }

    #[test]
    fn zero_app_size_rejected() {
        let mut c = stm32h503();
        c.reserve_size = 131_072 - 16_384 - 8_192;
        assert_eq!(derive(&c), Err(PartitionError::ZeroAppSize));
    }

    #[test]
    fn parse_cfg_section() {
        let text = "[board]\nname: x\n[memory]\nflash_origin: 0x08000000\nflash_size: 131072\npage_size: 8192\nbootloader_size: 16384\nreserve_size: 16384\nram_origin: 0x20000000\nram_size: 32768\n";
        let cfg = parse_memory_section(text).unwrap();
        assert_eq!(cfg, stm32h503());
    }
}

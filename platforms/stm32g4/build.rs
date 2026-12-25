//! BareBoot STM32G4 build script.
//!
//! Reads the board `.cfg` (INI-style `key: value` or TOML `key = value`) from
//! `BAREBOOT_CONFIG` / `BAREFOC_BOARD`, derives the universal partition layout
//! (`bareboot-partition`), and emits:
//!
//! - `memory.x` + `board_config_generated.rs` (partition consts, CAN pins,
//!   bitrate, transceiver-enable pin, host protocol selection)
//! - `safe_pins_generated.rs`, `status_led_generated.rs`,
//!   `transport_arbiter_generated.rs`
//! - the `host_can` cfg for `protocol: can` / `protocol: fdcan`
//!
//! References upstream: `bareBoot/platforms/stm32h503/build.rs` (same dialect
//! and partition/memory generation pattern).

use std::env;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

#[derive(Clone)]
struct BoardCfg {
    flash_origin: u32,
    flash_size: u32,
    ram_origin: u32,
    ram_size: u32,
    bootloader_size: u32,
    page_size: u32,
    reserve_size: Option<u32>,
    app_origin: Option<u32>,
    app_size: Option<u32>,
    mailbox_addr: Option<u32>,
    boot_window_ms: u32,
    host_protocol: String,
    host_peripheral: String,
    tx_pin: (char, u8),
    rx_pin: (char, u8),
    de_pin: Option<(char, u8, bool)>, // (port, pin, active_low)
    can_enable: Option<(char, u8, bool)>, // (port, pin, active_low)
    bitrate: u32,
    data_bitrate: u32,
    fd: bool,
    static_addr: u8,
    universal_led: Option<String>,
    power_led: Option<String>,
    comm_led: Option<String>,
    port_count: usize,
}

impl Default for BoardCfg {
    fn default() -> Self {
        Self {
            flash_origin: 0x0800_0000,
            flash_size: 131_072,
            ram_origin: 0x2000_0000,
            ram_size: 32_768,
            bootloader_size: 16_384,
            page_size: 2_048,
            reserve_size: None,
            app_origin: None,
            app_size: None,
            mailbox_addr: None,
            boot_window_ms: 1_500,
            host_protocol: "can".to_string(),
            host_peripheral: "FDCAN1".to_string(),
            tx_pin: ('B', 9),
            rx_pin: ('B', 8),
            de_pin: None,
            can_enable: None,
            bitrate: 1_000_000,
            data_bitrate: 0,
            fd: false,
            static_addr: 0x40,
            universal_led: None,
            power_led: None,
            comm_led: None,
            port_count: 1,
        }
    }
}

fn parse_num_u32(raw: &str) -> Option<u32> {
    let s = raw.split('#').next()?.trim().replace('_', "");
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

fn strip_str(raw: &str) -> Option<String> {
    let val = raw.split('#').next()?.trim();
    if val.is_empty() {
        return None;
    }
    let quote = val.chars().next()?;
    if quote == '"' || quote == '\'' {
        let rest = &val[1..];
        rest.find(quote).map(|end| rest[..end].to_string())
    } else {
        Some(val.to_string())
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match strip_str(raw)?.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parse a Klipper-style pin such as `PB9`, `PA_9`, or `!PC13` (the leading
/// polarity marker is allowed and ignored here).
fn parse_pin(spec: &str) -> Option<(char, u8)> {
    let s = spec.trim().trim_start_matches(['!', '^', '~']);
    let mut chars = s.chars();
    // Accept both Klipper-style `PB9` and bare `B9` forms.
    let mut port = chars.next()?.to_ascii_uppercase();
    if port == 'P' {
        port = chars.next()?.to_ascii_uppercase();
    }
    if !('A'..='H').contains(&port) {
        return None;
    }
    let rest: String = chars.collect();
    let rest = rest.trim_start_matches('_');
    rest.parse::<u8>().ok().filter(|p| *p <= 15).map(|p| (port, p))
}

/// LED / enable pin spec: `PIN` = active-high, `!PIN` = active-low.
fn parse_polarity_pin(spec: &str) -> Option<(char, u8, bool)> {
    let active_low = spec.trim().starts_with('!');
    let (port, pin) = parse_pin(spec)?;
    Some((port, pin, active_low))
}

fn parse_optional_pin_value(raw: &str) -> Option<String> {
    let trimmed = raw.split('#').next().unwrap_or(raw).trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        None
    } else {
        strip_str(trimmed).or_else(|| Some(trimmed.to_string()))
    }
}

fn is_host_port(section: &str) -> bool {
    let Some(suffix) = section.strip_prefix("communication.") else {
        return false;
    };
    let suffix = suffix.to_ascii_lowercase();
    suffix == "host"
        || suffix.starts_with("host_")
        || suffix.starts_with("can")
        || suffix.starts_with("fdcan")
}

fn parse_cfg(text: &str) -> BoardCfg {
    let mut cfg = BoardCfg::default();
    let mut section = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && !line.starts_with("[[") {
            if let Some(end) = line.find(']') {
                section = line[1..end].trim().replace(' ', ".");
            }
            continue;
        }
        let Some((k_raw, v_raw)) = line.split_once('=').or_else(|| line.split_once(':')) else {
            continue;
        };
        let key = k_raw.trim();
        match section.as_str() {
            "board" => match key {
                "universal_led" => cfg.universal_led = parse_optional_pin_value(v_raw),
                "power_led" => cfg.power_led = parse_optional_pin_value(v_raw),
                "comm_led" => cfg.comm_led = parse_optional_pin_value(v_raw),
                _ => {}
            },
            "memory" => match key {
                "flash_origin" | "flash_base" => if let Some(v) = parse_num_u32(v_raw) { cfg.flash_origin = v; },
                "flash_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.flash_size = v; },
                "ram_origin" | "ram_base" => if let Some(v) = parse_num_u32(v_raw) { cfg.ram_origin = v; },
                "ram_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.ram_size = v; },
                "bootloader_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.bootloader_size = v; },
                "page_size" | "sector_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.page_size = v; },
                "reserve_size" => cfg.reserve_size = parse_num_u32(v_raw),
                "app_origin" => cfg.app_origin = parse_num_u32(v_raw),
                "app_size" => cfg.app_size = parse_num_u32(v_raw),
                _ => {}
            },
            "bootloader" => match key {
                "mailbox_address" => cfg.mailbox_addr = parse_num_u32(v_raw),
                "boot_window_ms" => if let Some(v) = parse_num_u32(v_raw) { cfg.boot_window_ms = v; },
                _ => {}
            },
            s if is_host_port(s) => match key {
                "protocol" => if let Some(v) = strip_str(v_raw) { cfg.host_protocol = v.to_ascii_lowercase(); },
                "peripheral" => if let Some(v) = strip_str(v_raw) { cfg.host_peripheral = v.to_ascii_uppercase(); },
                "tx_pin" | "tx_scl_pin" | "can_tx_pin" => if let Some(p) = strip_str(v_raw).and_then(|p| parse_pin(&p)) { cfg.tx_pin = p; },
                "rx_pin" | "rx_sda_pin" | "can_rx_pin" => if let Some(p) = strip_str(v_raw).and_then(|p| parse_pin(&p)) { cfg.rx_pin = p; },
                "can_enable_pin" | "enable_pin" => cfg.can_enable = strip_str(v_raw).and_then(|p| parse_polarity_pin(&p)),
                "de_pin" | "tx_enable_pin" => cfg.de_pin = strip_str(v_raw).and_then(|p| parse_polarity_pin(&p)),
                "bitrate" => if let Some(v) = parse_num_u32(v_raw) { cfg.bitrate = v; },
                "data_bitrate" | "fd_bitrate" => if let Some(v) = parse_num_u32(v_raw) { cfg.data_bitrate = v; },
                "fd" | "fdcan" => if let Some(v) = parse_bool(v_raw) { cfg.fd = v; },
                "address" => if let Some(v) = parse_num_u32(v_raw) { cfg.static_addr = v as u8; },
                _ => {}
            },
            _ => {}
        }
    }
    cfg
}

/// Count `[communication ...]` sections whose port is marked
/// `bootloader: true` (drives the multi-transport arbiter decision).
fn count_bootloader_ports(text: &str) -> usize {
    let mut count = 0;
    let mut in_comm = false;
    let mut is_bootloader = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if in_comm && is_bootloader {
                count += 1;
            }
            in_comm = line.starts_with("[communication");
            is_bootloader = false;
            continue;
        }
        if let Some((k, v)) = line.split_once('=').or_else(|| line.split_once(':')) {
            if k.trim() == "bootloader" && v.trim().trim_matches('"') == "true" {
                is_bootloader = true;
            }
        }
    }
    if in_comm && is_bootloader {
        count += 1;
    }
    count
}

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    File::create(out.join("device.x")).unwrap().write_all(b"").unwrap();

    let config_path = env::var("BAREBOOT_CONFIG").ok().or_else(|| env::var("BAREFOC_BOARD").ok());
    let text = match config_path {
        Some(ref path) => {
            println!("cargo:rerun-if-changed={path}");
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("Failed to read config {path}: {e}"))
        }
        None => String::new(),
    };
    let mut cfg = parse_cfg(&text);
    cfg.port_count = count_bootloader_ports(&text).max(1);

    // ---- Host transport selection ----
    let protocol = cfg.host_protocol.as_str();
    match protocol {
        "can" | "fdcan" => {
            if env::var_os("CARGO_FEATURE_HOST_CAN").is_none() {
                panic!("host protocol '{protocol}' requires --features host-can");
            }
            println!("cargo:rustc-cfg=host_can");
        }
        "uart-multibus" => {
            if env::var_os("CARGO_FEATURE_UART_MULTIBUS").is_none() {
                panic!("host protocol 'uart-multibus' requires --features uart-multibus");
            }
            if cfg.host_peripheral != "USART1" {
                panic!(
                    "unsupported uart-multibus peripheral '{}' on stm32g4 (expected USART1)",
                    cfg.host_peripheral
                );
            }
            println!("cargo:rustc-cfg=host_uart_multibus");
        }
        other => panic!(
            "unsupported host protocol '{other}' on stm32g4 (expected 'can', 'fdcan', or 'uart-multibus')"
        ),
    }
    println!("cargo:rustc-check-cfg=cfg(host_can)");
    println!("cargo:rustc-check-cfg=cfg(host_uart_multibus)");

    // ---- Partition derivation (validated like stm32h503) ----
    let reserve_size = cfg.reserve_size.unwrap_or(0);
    let part_cfg = bareboot_partition::MemoryConfig {
        flash_base: cfg.flash_origin,
        flash_size: cfg.flash_size,
        sector_size: cfg.page_size,
        bootloader_size: cfg.bootloader_size,
        reserve_size,
        ram_base: cfg.ram_origin,
        ram_size: cfg.ram_size,
    };
    let derived = bareboot_partition::derive(&part_cfg)
        .unwrap_or_else(|e| panic!("partition derivation failed: {e}"));
    if let Some(app_origin) = cfg.app_origin {
        assert_eq!(
            app_origin, derived.app_base,
            "[memory] app_origin {app_origin:#010X} does not match derived app_base {:#010X}",
            derived.app_base
        );
    }
    if let Some(app_size) = cfg.app_size {
        assert_eq!(
            app_size, derived.app_size,
            "[memory] app_size {app_size} does not match derived app_size {}",
            derived.app_size
        );
    }
    if let Some(mailbox_addr) = cfg.mailbox_addr {
        assert_eq!(
            mailbox_addr, derived.mailbox_addr,
            "[memory] mailbox_address {mailbox_addr:#010X} does not match derived mailbox {:#010X}",
            derived.mailbox_addr
        );
    }

    let memory_x = bareboot_partition::emit_memory_x(&part_cfg, &derived);
    File::create(out.join("memory.x")).unwrap().write_all(memory_x.as_bytes()).unwrap();

    // ---- board_config_generated.rs ----
    let (en_port, en_pin, en_active_low) = match cfg.can_enable {
        Some(v) => (v.0, v.1, v.2),
        None => ('A', 0, false),
    };
    let en_const = match cfg.can_enable {
        Some((p, n, low)) => format!("Some(('{p}', {n}, {low}))"),
        None => "None".to_string(),
    };
    let de_const = match cfg.de_pin {
        Some((p, n, low)) => format!("Some(('{p}', {n}, {low}))"),
        None => "None".to_string(),
    };
    let uart_af: u8 = match cfg.host_peripheral.as_str() {
        "LPUART1" => 12,
        _ => 7, // USART1/2/3 on STM32G4
    };
    let board_cfg_rs = format!(
        "{}{}{}",
        bareboot_partition::emit_consts(&part_cfg, &derived),
        format!("pub const PAGE_SIZE: usize = {};\n", cfg.page_size),
        format!(
            "pub const BOOT_WINDOW_MS: u32 = {};\n\
             pub const HOST_STATIC_ADDR: u8 = 0x{:02X};\n\
             pub const HOST_BITRATE: u32 = {};\n\
             pub const HOST_DATA_BITRATE: u32 = {};\n\
             pub const HOST_PROTOCOL: &str = \"{protocol}\";\n\
             pub const CAN_USE_FD_FRAMES: bool = {};\n\
             pub const CAN_TX_PORT: char = '{}';\n\
             pub const CAN_TX_PIN: u8 = {};\n\
             pub const CAN_RX_PORT: char = '{}';\n\
             pub const CAN_RX_PIN: u8 = {};\n\
             pub const CAN_ENABLE_CONFIG: Option<(char, u8, bool)> = {en_const};\n\
             pub const CAN_ENABLE_PORT: char = '{en_port}';\n\
             pub const CAN_ENABLE_PIN: u8 = {en_pin};\n\
             pub const CAN_ENABLE_ACTIVE_LOW: bool = {en_active_low};\n\
             pub const HOST_UART_TX_PORT: char = '{}';\n\
             pub const HOST_UART_TX_PIN: u8 = {};\n\
             pub const HOST_UART_RX_PORT: char = '{}';\n\
             pub const HOST_UART_RX_PIN: u8 = {};\n\
             pub const HOST_UART_AF: u8 = {uart_af};\n\
             pub const HOST_DE_CONFIG: Option<(char, u8, bool)> = {de_const};\n",
            cfg.boot_window_ms,
            cfg.static_addr,
            cfg.bitrate,
            cfg.data_bitrate,
            cfg.fd,
            cfg.tx_pin.0,
            cfg.tx_pin.1,
            cfg.rx_pin.0,
            cfg.rx_pin.1,
            cfg.tx_pin.0,
            cfg.tx_pin.1,
            cfg.rx_pin.0,
            cfg.rx_pin.1,
        ),
    );
    File::create(out.join("board_config_generated.rs"))
        .unwrap()
        .write_all(board_cfg_rs.as_bytes())
        .unwrap();

    // ---- safe_pins_generated.rs (env override only) ----
    let mut safe_pins: Vec<(char, u8, &str)> = Vec::new();
    if let Ok(raw) = env::var("BAREBOOT_SAFE_PINS") {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (port, pin) = parse_pin(trimmed)
                .unwrap_or_else(|| panic!("Invalid Klipper pin in BAREBOOT_SAFE_PINS: {trimmed}"));
            let mode = if trimmed.starts_with('!') { "OutputHigh" } else { "OutputLow" };
            safe_pins.push((port, pin, mode));
        }
    }
    let mut generated = String::from(
        "pub static INITIAL_SAFE_PINS: &[bareboot_core::SafePin] = &bareboot_core::initial_safe_pins![\n",
    );
    for (port, pin, mode) in safe_pins {
        generated.push_str(&format!("    ('{port}', {pin}, {mode}),\n"));
    }
    generated.push_str("];\n");
    File::create(out.join("safe_pins_generated.rs"))
        .unwrap()
        .write_all(generated.as_bytes())
        .unwrap();

    // ---- transport_arbiter_generated.rs ----
    let use_multi = cfg.port_count >= 2;
    let transport_rs = format!(
        "#[allow(dead_code)]\npub const BOOTLOADER_PORT_COUNT: usize = {};\n\
         #[allow(dead_code)]\npub const USE_MULTI_TRANSPORT_ARBITER: bool = {use_multi};\n",
        cfg.port_count
    );
    File::create(out.join("transport_arbiter_generated.rs"))
        .unwrap()
        .write_all(transport_rs.as_bytes())
        .unwrap();

    // ---- status_led_generated.rs ----
    let mut status_led_rs = String::new();
    for (const_name, field_name, spec_opt) in [
        ("UNIVERSAL_LED_CONFIG", "universal_led", cfg.universal_led.as_deref()),
        ("POWER_LED_CONFIG", "power_led", cfg.power_led.as_deref()),
        ("COMM_LED_CONFIG", "comm_led", cfg.comm_led.as_deref()),
    ] {
        match spec_opt.map(str::trim) {
            Some("") | None => status_led_rs.push_str(&format!(
                "#[allow(dead_code)]\npub const {const_name}: Option<(char, u8, bool)> = None;\n"
            )),
            Some(spec) => {
                let (port, pin, low) = parse_polarity_pin(spec)
                    .unwrap_or_else(|| panic!("Invalid [board].{field_name} pin: {spec}"));
                status_led_rs.push_str(&format!(
                    "#[allow(dead_code)]\npub const {const_name}: Option<(char, u8, bool)> = Some(('{port}', {pin}, {low}));\n"
                ));
            }
        }
    }
    File::create(out.join("status_led_generated.rs"))
        .unwrap()
        .write_all(status_led_rs.as_bytes())
        .unwrap();

    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-env-changed=BAREBOOT_SAFE_PINS");
    println!("cargo:rerun-if-env-changed=BAREBOOT_CONFIG");
    println!("cargo:rerun-if-env-changed=BAREFOC_BOARD");
}

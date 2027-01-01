use std::env;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

fn parse_klipper_pin(spec: &str) -> Option<(char, u8, &'static str)> {
    let mut rest = spec.trim();
    if rest.is_empty() {
        return None;
    }
    let mut inverted = false;
    let mut pull_up = false;
    let mut pull_down = false;
    while let Some(b) = rest.as_bytes().first().copied() {
        match b {
            b'!' => inverted = true,
            b'^' => pull_up = true,
            b'~' => pull_down = true,
            _ => break,
        }
        rest = &rest[1..];
    }
    if pull_up && pull_down {
        return None;
    }
    let mode = if pull_up {
        "InputPullUp"
    } else if pull_down {
        "InputPullDown"
    } else if inverted {
        "OutputLow"
    } else {
        "OutputHigh"
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let (port, num_start) = if bytes[0] == b'P' || bytes[0] == b'p' {
        ((bytes[1] as char).to_ascii_uppercase(), 2)
    } else {
        ((bytes[0] as char).to_ascii_uppercase(), 1)
    };
    if !('A'..='Z').contains(&port) {
        return None;
    }
    let pin: u8 = rest[num_start..].parse().ok()?;
    if pin > 31 {
        return None;
    }
    Some((port, pin, mode))
}

fn parse_status_led_pin(spec: &str) -> Option<(char, u8, bool)> {
    let mut rest = spec.trim();
    if rest.is_empty() {
        return None;
    }
    let mut active_low = false;
    if let Some(stripped) = rest.strip_prefix('!') {
        active_low = true;
        rest = stripped.trim();
    }
    let bytes = rest.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let (port, num_start) = if bytes[0] == b'P' || bytes[0] == b'p' {
        ((bytes[1] as char).to_ascii_uppercase(), 2)
    } else {
        ((bytes[0] as char).to_ascii_uppercase(), 1)
    };
    if !('A'..='H').contains(&port) {
        return None;
    }
    let pin: u8 = rest[num_start..].parse().ok()?;
    if pin > 15 {
        return None;
    }
    Some((port, pin, active_low))
}

fn count_bootloader_ports_from_toml(toml_text: &str) -> usize {
    let mut in_comm_port = false;
    let mut is_bootloader = false;
    let mut count = 0usize;
    for raw_line in toml_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if in_comm_port && is_bootloader {
                count += 1;
            }
            in_comm_port = line.starts_with("[communication.") && !line.starts_with("[[");
            is_bootloader = false;
            continue;
        }
        if in_comm_port {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "bootloader" && v.trim() == "true" {
                    is_bootloader = true;
                }
            }
        }
    }
    if in_comm_port && is_bootloader {
        count += 1;
    }
    count
}

fn parse_num_u32(raw: &str) -> Option<u32> {
    let s = raw.split('#').next()?.trim().replace('_', "");
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

fn strip_toml_str(raw: &str) -> Option<String> {
    let val = raw.split('#').next()?.trim();
    if val.is_empty() {
        return None;
    }
    let quote = val.chars().next()?;
    if quote == '"' || quote == '\'' {
        let rest = &val[1..];
        if let Some(end) = rest.find(quote) {
            return Some(rest[..end].to_string());
        }
        None
    } else {
        // Bare-token values (`protocol: i2c`, `peripheral: I2C2`) are accepted
        // alongside quoted TOML strings by the bareboot.cfg dialect.
        Some(val.to_string())
    }
}

fn pin_spec_to_safe_inactive(spec: &str) -> Option<(char, u8, &'static str)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('^') || trimmed.starts_with('~') {
        return parse_klipper_pin(trimmed);
    }
    // In barefoc.toml [gate_driver], `!PIN` means active-low (safe inactive = OutputHigh),
    // while `PIN` means active-high (safe inactive = OutputLow).
    let (port, pin, _) = parse_klipper_pin(trimmed)?;
    let mode = if trimmed.starts_with('!') {
        "OutputHigh"
    } else {
        "OutputLow"
    };
    Some((port, pin, mode))
}

fn extract_gate_driver_safe_pins_from_toml(toml_text: &str) -> Vec<(char, u8, &'static str)> {
    const PIN_KEYS: &[&str] = &[
        "high_pwm_pin",
        "low_pwm_pin",
        "pwm_pin",
        "en_pin",
        "dir_pin",
        "sleep_pin",
        "cs_pin",
        "fault_pin",
        "inh_a",
        "inh_b",
        "inh_c",
        "inl_a",
        "inl_b",
        "inl_c",
    ];
    let mut pins: Vec<(char, u8, &'static str)> = Vec::new();
    let mut in_gate_driver = false;
    for raw_line in toml_text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_gate_driver = line == "[gate_driver]"
                || line.starts_with("[gate_driver.")
                || line.starts_with("[[gate_driver.");
            continue;
        }
        if !in_gate_driver {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if !PIN_KEYS.contains(&key) {
            continue;
        }
        let val = v.trim();
        if val.starts_with('[') {
            let inner = val.trim_start_matches('[').trim_end_matches(']');
            for item in inner.split(',') {
                if let Some(s) = strip_toml_str(item) {
                    if let Some(entry) = pin_spec_to_safe_inactive(&s) {
                        if !pins.iter().any(|&(p, n, _)| p == entry.0 && n == entry.1) {
                            pins.push(entry);
                        }
                    }
                }
            }
        } else if let Some(s) = strip_toml_str(val) {
            if let Some(entry) = pin_spec_to_safe_inactive(&s) {
                if !pins.iter().any(|&(p, n, _)| p == entry.0 && n == entry.1) {
                    pins.push(entry);
                }
            }
        }
    }
    pins
}

fn parse_gpio_port_pin(spec: &str) -> Option<(char, u8)> {
    let (port, pin, _) = parse_status_led_pin(spec)?;
    Some((port, pin))
}

struct ParsedBoardToml {
    flash_origin: u32,
    flash_size: u32,
    ram_origin: u32,
    ram_size: u32,
    bootloader_origin: u32,
    bootloader_size: u32,
    app_origin: u32,
    app_size: u32,
    reserve_size: Option<u32>,
    page_size: u32,
    mailbox_addr: u32,
    boot_window_ms: u32,
    host_protocol: String,
    host_peripheral: String,
    host_scl: (char, u8),
    host_sda: (char, u8),
    /// UART Multibus explicit DOWN (host TX -> node RX) pin (task 1.5/D5).
    host_down: Option<(char, u8)>,
    /// UART Multibus explicit UP (node TX -> host RX, shared) pin.
    host_up: Option<(char, u8)>,
    /// True when `data_pin` was specified for single-wire `HDSEL` mode.
    host_data_pin_set: bool,
    host_bitrate: u32,
    host_static_addr: u8,
    universal_led: Option<String>,
    power_led: Option<String>,
    comm_led: Option<String>,
    bl_port_count: usize,
}

impl Default for ParsedBoardToml {
    fn default() -> Self {
        Self {
            flash_origin: 0x0800_0000,
            flash_size: 131_072,
            ram_origin: 0x2000_0000,
            ram_size: 32_768,
            bootloader_origin: 0x0800_0000,
            bootloader_size: 16_384,
            app_origin: 0x0800_4000,
            app_size: 90_112,
            reserve_size: None,
            page_size: 8_192,
            mailbox_addr: 0x2000_7FE0,
            boot_window_ms: 1500,
            // Default preserves the historical I3C-only target behaviour.
            host_protocol: "i3c".to_string(),
            host_peripheral: "I3C2".to_string(),
            host_scl: ('B', 3),
            host_sda: ('B', 4),
            host_down: None,
            host_up: None,
            host_data_pin_set: false,
            host_bitrate: 250_000,
            host_static_addr: 0x40,
            universal_led: Some("!PA1".to_string()),
            power_led: None,
            comm_led: None,
            bl_port_count: 1,
        }
    }
}

fn parse_optional_led_value(v_raw: &str) -> Option<String> {
    let trimmed = v_raw.split('#').next().unwrap_or(v_raw).trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        None
    } else {
        strip_toml_str(trimmed).or_else(|| Some(trimmed.to_string()))
    }
}

/// True when a `[communication <port>]` section names the bootloader host
/// port. Unified `barefoc.cfg` files carry several comm sections (e.g.
/// `[communication sensor_bus]` next to `[communication host_bus]`); only
/// the host port may populate the bootloader's `host_*` fields — otherwise
/// later sensor sections would overwrite the host pins/protocol.
fn is_bootloader_host_port(section: &str) -> bool {
    let Some(suffix) = section.strip_prefix("communication.") else {
        return false;
    };
    let suffix = suffix.to_ascii_lowercase();
    suffix == "host"
        || suffix.starts_with("host_")
        || suffix.starts_with("i2c")
        || suffix.starts_with("i3c")
        || suffix.starts_with("uart")
        || suffix == "usb"
}

fn parse_board_toml(toml_text: &str) -> ParsedBoardToml {
    let mut cfg = ParsedBoardToml {
        universal_led: None,
        power_led: None,
        comm_led: None,
        ..ParsedBoardToml::default()
    };
    cfg.bl_port_count = count_bootloader_ports_from_toml(toml_text);

    let mut section = String::new();
    let mut app_origin_set = false;
    let mut app_size_set = false;

    for raw_line in toml_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && !line.starts_with("[[") {
            if let Some(end) = line.find(']') {
                // Accept both `[communication host]` and `[communication.host]`.
                section = line[1..end].trim().replace(' ', ".");
            }
            continue;
        }
        // bareboot.cfg uses INI-style `key: value`; accept TOML `key = value` too.
        let Some((k_raw, v_raw)) = line.split_once('=').or_else(|| line.split_once(':')) else {
            continue;
        };
        let key = k_raw.trim();
        match section.as_str() {
            "board" => match key {
                "universal_led" => cfg.universal_led = parse_optional_led_value(v_raw),
                "power_led" => cfg.power_led = parse_optional_led_value(v_raw),
                "comm_led" => cfg.comm_led = parse_optional_led_value(v_raw),
                _ => {}
            },
            "memory" => match key {
                "flash_origin" => if let Some(v) = parse_num_u32(v_raw) { cfg.flash_origin = v; },
                "flash_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.flash_size = v; },
                "ram_origin" => if let Some(v) = parse_num_u32(v_raw) { cfg.ram_origin = v; },
                "ram_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.ram_size = v; },
                "bootloader_origin" => if let Some(v) = parse_num_u32(v_raw) { cfg.bootloader_origin = v; },
                "bootloader_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.bootloader_size = v; },
                "app_origin" => if let Some(v) = parse_num_u32(v_raw) { cfg.app_origin = v; app_origin_set = true; },
                "app_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.app_size = v; app_size_set = true; },
                "reserve_size" => { cfg.reserve_size = parse_num_u32(v_raw); },
                "page_size" => if let Some(v) = parse_num_u32(v_raw) { cfg.page_size = v; },
                _ => {}
            },
            "bootloader" => match key {
                "mailbox_address" => if let Some(v) = parse_num_u32(v_raw) { cfg.mailbox_addr = v; },
                "boot_window_ms" => if let Some(v) = parse_num_u32(v_raw) { cfg.boot_window_ms = v; },
                _ => {}
            },
            s if is_bootloader_host_port(s) => match key {
                "protocol" => if let Some(s) = strip_toml_str(v_raw) { cfg.host_protocol = s.to_ascii_lowercase(); },
                "peripheral" => if let Some(s) = strip_toml_str(v_raw) { cfg.host_peripheral = s.to_ascii_uppercase(); },
                "scl_pin" | "tx_pin" | "tx_scl_pin" => if let Some(s) = strip_toml_str(v_raw).and_then(|p| parse_gpio_port_pin(&p)) { cfg.host_scl = s; cfg.host_up = Some(s); },
                "sda_pin" | "rx_pin" | "rx_sda_pin" => if let Some(s) = strip_toml_str(v_raw).and_then(|p| parse_gpio_port_pin(&p)) { cfg.host_sda = s; cfg.host_down = Some(s); },
                "data_pin" => if let Some(s) = strip_toml_str(v_raw).and_then(|p| parse_gpio_port_pin(&p)) { cfg.host_up = Some(s); cfg.host_down = Some(s); cfg.host_sda = s; cfg.host_scl = s; cfg.host_data_pin_set = true; },
                "bitrate" => if let Some(v) = parse_num_u32(v_raw) { cfg.host_bitrate = v; },
                "address" => if let Some(v) = parse_num_u32(v_raw) { cfg.host_static_addr = v as u8; },
                _ => {}
            },
            s if is_bootloader_host_port(s) => {
                let port_name = s.trim_start_matches("communication.").to_ascii_lowercase();
                if port_name.starts_with("i3c") || port_name.starts_with("i2c") {
                    // Section names such as `[communication.i2c0]` imply the protocol
                    // unless an explicit `protocol =` key overrides it below.
                    if port_name.starts_with("i2c") {
                        cfg.host_protocol = "i2c".to_string();
                    } else {
                        cfg.host_protocol = "i3c".to_string();
                    }
                    if let Some(last_non_digit) = port_name.rfind(|c: char| !c.is_ascii_digit()) {
                        let (prefix, suffix) = port_name.split_at(last_non_digit + 1);
                        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                            cfg.host_peripheral = format!("{}{}", prefix.to_ascii_uppercase(), suffix);
                        }
                    }
                    match key {
                        "protocol" => if let Some(s) = strip_toml_str(v_raw) { cfg.host_protocol = s.to_ascii_lowercase(); },
                        "peripheral" => if let Some(s) = strip_toml_str(v_raw) { cfg.host_peripheral = s.to_ascii_uppercase(); },
                        "scl_pin" | "tx_pin" | "tx_scl_pin" => if let Some(s) = strip_toml_str(v_raw).and_then(|p| parse_gpio_port_pin(&p)) { cfg.host_scl = s; },
                        "sda_pin" | "rx_pin" | "rx_sda_pin" => if let Some(s) = strip_toml_str(v_raw).and_then(|p| parse_gpio_port_pin(&p)) { cfg.host_sda = s; },
                        "address" => if let Some(v) = parse_num_u32(v_raw) { cfg.host_static_addr = v as u8; },
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    // Universal layout (bareboot-partition): [bootloader][commit][app][reserve].
    // reserve_size is REQUIRED (explicit, may be 0) — no silent defaults.
    let reserve_size = cfg.reserve_size.expect(
        "[memory] reserve_size is required (explicit, may be 0) — see bareboot-partition",
    );
    if cfg.bootloader_origin != cfg.flash_origin {
        panic!("[memory] bootloader_origin must equal flash_origin (universal layout starts at flash base)");
    }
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
    if app_origin_set && cfg.app_origin != derived.app_base {
        panic!("[memory] app_origin {0:#010X} does not match derived app_base {1:#010X} (bootloader|commit|app|reserve)", cfg.app_origin, derived.app_base);
    }
    if app_size_set && cfg.app_size != derived.app_size {
        panic!("[memory] app_size {} does not match derived app_size {}", cfg.app_size, derived.app_size);
    }
    if cfg.mailbox_addr != derived.mailbox_addr {
        panic!("[memory] mailbox_address {0:#010X} does not match derived mailbox {1:#010X} (RAM_END-32)", cfg.mailbox_addr, derived.mailbox_addr);
    }
    cfg.app_origin = derived.app_base;
    cfg.app_size = derived.app_size;

    // UART Multibus / Single-Wire / RS-485: uses standard tx_pin (UP/TX) and
    // rx_pin (DOWN/RX), or data_pin (HDSEL). Map them onto the generated
    // SCL/SDA const names so clock-enable plumbing keeps working.
    if matches!(
        cfg.host_protocol.as_str(),
        "uart-multibus" | "uart-single-wire" | "rs485"
    ) {
        let down = cfg.host_down.expect(
            "[communication] multi-drop UART requires rx_pin (or data_pin for uart-single-wire)",
        );
        let up = cfg.host_up.expect(
            "[communication] multi-drop UART requires tx_pin (or data_pin for uart-single-wire)",
        );
        cfg.host_scl = down;
        cfg.host_sda = up;
    }

    cfg
}

fn main() {
    let out = &PathBuf::from(env::var_os("OUT_DIR").unwrap());
    File::create(out.join("device.x"))
        .unwrap()
        .write_all(b"")
        .unwrap();

    let config_path = env::var("BAREBOOT_CONFIG")
        .ok()
        .or_else(|| env::var("BAREFOC_BOARD").ok());
    let (parsed, toml_safe_pins) = if let Some(ref path) = config_path {
        println!("cargo:rerun-if-changed={path}");
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("Failed to read config {path}: {e}"));
        (
            parse_board_toml(&text),
            extract_gate_driver_safe_pins_from_toml(&text),
        )
    } else {
        (ParsedBoardToml::default(), Vec::new())
    };

    // Compile-time host transport selection. `protocol` comes from
    // `[communication.*]`; `peripheral` selects I2C1/I2C2/I3C1/I3C2/USART1.
    let protocol = parsed.host_protocol.as_str();
    let is_hdsel = protocol == "uart-single-wire" && parsed.host_data_pin_set;
    let peripheral = if matches!(protocol, "uart" | "uart-multibus" | "uart-single-wire") && parsed.host_peripheral == "I3C2" {
        "USART1"
    } else {
        parsed.host_peripheral.as_str()
    };
    if protocol == "usb" {
        if !peripheral.starts_with("USB") {
            panic!("host protocol 'usb' conflicts with peripheral '{peripheral}' (expected USB peripheral, e.g. USBFS)");
        }
    } else if matches!(protocol, "uart" | "uart-multibus" | "uart-single-wire") {
        if !peripheral.starts_with("USART") {
            panic!("host protocol '{protocol}' conflicts with peripheral '{peripheral}' (expected USART peripheral)");
        }
    } else {
        let peripheral_is_i2c = peripheral.starts_with("I2C");
        if (protocol == "i2c") != peripheral_is_i2c {
            panic!(
                "host protocol '{protocol}' conflicts with peripheral '{peripheral}' (expected {} peripheral)",
                if protocol == "i2c" { "I2C" } else { "I3C" }
            );
        }
    }
    match protocol {
        "i2c" => println!("cargo:rustc-cfg=host_i2c"),
        "i3c" => println!("cargo:rustc-cfg=host_i3c"),
        "uart" => println!("cargo:rustc-cfg=host_uart"),
        "uart-multibus" => println!("cargo:rustc-cfg=host_uart_multibus"),
        "uart-single-wire" => {
            println!("cargo:rustc-cfg=host_uart_multibus");
            if is_hdsel {
                println!("cargo:rustc-cfg=uart_wire_single_hdsel");
            }
        }
        "usb" => {
            if std::env::var_os("CARGO_FEATURE_HOST_USB").is_none() {
                panic!("host protocol 'usb' requires --features host-usb");
            }
            println!("cargo:rustc-cfg=host_usb");
        }
        other => panic!("unsupported host protocol '{other}' (expected 'i2c', 'i3c', 'uart', 'uart-multibus', 'uart-single-wire', or 'usb')"),
    }
    println!("cargo:rustc-check-cfg=cfg(host_i2c)");
    println!("cargo:rustc-check-cfg=cfg(host_i3c)");
    println!("cargo:rustc-check-cfg=cfg(host_uart)");
    println!("cargo:rustc-check-cfg=cfg(host_uart_multibus)");
    println!("cargo:rustc-check-cfg=cfg(uart_wire_single_hdsel)");
    println!("cargo:rustc-check-cfg=cfg(host_usb)");

    let mut safe_pins = toml_safe_pins;
    if let Ok(raw) = env::var("BAREBOOT_SAFE_PINS") {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(entry) = parse_klipper_pin(trimmed) {
                if let Some(existing) = safe_pins.iter_mut().find(|(p, n, _)| *p == entry.0 && *n == entry.1) {
                    *existing = entry;
                } else {
                    safe_pins.push(entry);
                }
            } else {
                panic!("Invalid Klipper pin in BAREBOOT_SAFE_PINS: {trimmed}");
            }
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

    let part_cfg = bareboot_partition::MemoryConfig {
        flash_base: parsed.flash_origin,
        flash_size: parsed.flash_size,
        sector_size: parsed.page_size,
        bootloader_size: parsed.bootloader_size,
        reserve_size: parsed.reserve_size.expect("reserve_size validated in parse"),
        ram_base: parsed.ram_origin,
        ram_size: parsed.ram_size,
    };
    let derived = bareboot_partition::derive(&part_cfg).expect("partition derivation (validated in parse)");
    let memory_x = bareboot_partition::emit_memory_x(&part_cfg, &derived);
    File::create(out.join("memory.x"))
        .unwrap()
        .write_all(memory_x.as_bytes())
        .unwrap();

    let app_base = parsed.app_origin;
    let app_end = parsed.app_origin + parsed.app_size;
    let commit_base = app_end;
    let commit_size = parsed.page_size;
    let page_size = parsed.page_size;

    // STM32H503 address map (verified against stm32-metapac + RCC h50 fieldsets):
    //   I2C1 @ APB1L 0x4000_5400, APB1LRSTR/APB1LENR bit 21, AF4 on PB6/PB7.
    //   I2C2 @ APB1L 0x4000_5800, APB1LRSTR/APB1LENR bit 22, AF8 on PB3/PB4.
    //   I3C1 @ APB1L 0x4000_5C00, bit 23 (AF4); I3C2 @ APB3 0x4400_3000, bit 9 (AF3).
    let (host_af, i2c_base, i2c_rstr_off, i2c_enr_off, i2c_bit, i3c_base, i3c_rstr_off, i3c_enr_off, i3c_bit) =
        match peripheral {
            "USART1" => (7, 0x4000_5400, 0x074, 0x09C, 21, 0x4000_5C00, 0x074, 0x09C, 23),
            "I3C1" => (4, 0x4000_5400, 0x074, 0x09C, 21, 0x4000_5C00, 0x074, 0x09C, 23),
            "I2C1" => (4, 0x4000_5400, 0x074, 0x09C, 21, 0x4000_5C00, 0x074, 0x09C, 23),
            "I2C2" => (8, 0x4000_5800, 0x074, 0x09C, 22, 0x4000_5C00, 0x074, 0x09C, 23),
            "USBFS" => (10, 0x4000_5800, 0x074, 0x09C, 22, 0x4000_5C00, 0x074, 0x09C, 23),
            _ => (3, 0x4000_5400, 0x074, 0x09C, 21, 0x4400_3000, 0x080, 0x0A8, 9), // I3C2
        };

    // UART Multibus always boots at the 115200 discovery tier (task 1.5);
    // the operating tier is raised per-session via channel-0 SET_BAUD.
    let host_bitrate = if matches!(protocol, "uart-multibus" | "uart-single-wire") { 115_200 } else { parsed.host_bitrate };
    let (down_port, down_pin) = parsed.host_down.unwrap_or(parsed.host_scl);
    let (up_port, up_pin) = parsed.host_up.unwrap_or(parsed.host_sda);
    let board_cfg_rs = format!(
        "{}{}{}",
        bareboot_partition::emit_consts(&part_cfg, &derived),
        format!("pub const PAGE_SIZE: usize = {page_size};\n"),
        format!("pub const BOOT_WINDOW_MS: u32 = {};\n\
         pub const HOST_STATIC_ADDR: u8 = 0x{:02X};\n\
         pub const HOST_BITRATE: u32 = {host_bitrate};\n\
         pub const HOST_PROTOCOL: &str = \"{protocol}\";\n\
         pub const I2C_BASE: u32 = 0x{i2c_base:08X};\n\
         pub const RCC_I2C_RSTR_OFFSET: u32 = 0x{i2c_rstr_off:03X};\n\
         pub const RCC_I2C_ENR_OFFSET: u32 = 0x{i2c_enr_off:03X};\n\
         pub const RCC_I2C_BIT: u32 = {i2c_bit};\n\
         pub const I3C_BASE: u32 = 0x{i3c_base:08X};\n\
         pub const RCC_I3C_RSTR_OFFSET: u32 = 0x{i3c_rstr_off:03X};\n\
         pub const RCC_I3C_ENR_OFFSET: u32 = 0x{i3c_enr_off:03X};\n\
         pub const RCC_I3C_BIT: u32 = {i3c_bit};\n\
         pub const HOST_SCL_PORT: char = '{}';\n\
         pub const HOST_SCL_PIN: u8 = {};\n\
         pub const HOST_SDA_PORT: char = '{}';\n\
         pub const HOST_SDA_PIN: u8 = {};\n\
         pub const HOST_AF: u8 = {host_af};\n\
         pub const HOST_DOWN_PORT: char = '{down_port}';\n\
         pub const HOST_DOWN_PIN: u8 = {down_pin};\n\
         pub const HOST_UP_PORT: char = '{up_port}';\n\
         pub const HOST_UP_PIN: u8 = {up_pin};\n\
         #[allow(dead_code)]\n\
         pub const HOST_HDSEL: bool = {is_hdsel};\n",
        parsed.boot_window_ms,
        parsed.host_static_addr,
        parsed.host_scl.0,
        parsed.host_scl.1,
        parsed.host_sda.0,
        parsed.host_sda.1,
    ));
    File::create(out.join("board_config_generated.rs"))
        .unwrap()
        .write_all(board_cfg_rs.as_bytes())
        .unwrap();

    let bl_port_count = parsed.bl_port_count;
    let use_multi_arbiter = bl_port_count >= 2;
    let transport_rs = format!(
        "#[allow(dead_code)]\npub const BOOTLOADER_PORT_COUNT: usize = {bl_port_count};\n#[allow(dead_code)]\npub const USE_MULTI_TRANSPORT_ARBITER: bool = {use_multi_arbiter};\n"
    );
    File::create(out.join("transport_arbiter_generated.rs"))
        .unwrap()
        .write_all(transport_rs.as_bytes())
        .unwrap();

    let mut status_led_rs = String::new();
    let mut seen_leds: Vec<((char, u8), &str)> = Vec::new();
    for (const_name, field_name, spec_opt) in [
        ("UNIVERSAL_LED_CONFIG", "universal_led", parsed.universal_led.as_deref()),
        ("POWER_LED_CONFIG", "power_led", parsed.power_led.as_deref()),
        ("COMM_LED_CONFIG", "comm_led", parsed.comm_led.as_deref()),
    ] {
        match spec_opt.map(str::trim) {
            Some("") | None => {
                status_led_rs.push_str(&format!(
                    "#[allow(dead_code)]\npub const {const_name}: Option<(char, u8, bool)> = None;\n"
                ));
            }
            Some(spec) => {
                let (port, pin, active_low) = parse_status_led_pin(spec)
                    .unwrap_or_else(|| panic!("Invalid [board].{field_name} pin: {spec}"));
                if let Some((_, prev)) = seen_leds.iter().find(|(pp, _)| *pp == (port, pin)) {
                    panic!("Pin conflict: [board].{field_name} (P{port}{pin}) duplicates [board].{prev}");
                }
                seen_leds.push(((port, pin), field_name));
                status_led_rs.push_str(&format!(
                    "#[allow(dead_code)]\npub const {const_name}: Option<(char, u8, bool)> = Some(('{port}', {pin}, {active_low}));\n"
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

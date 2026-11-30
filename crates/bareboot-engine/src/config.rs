use bareboot_client::BarebootConfig;
use std::collections::BTreeMap;
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

fn default_boot_window() -> u32 {
    250
}

fn default_preserve_nvm() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_bootloader_type() -> String {
    "bareboot".to_string()
}

fn default_system_clock() -> u32 {
    64_000_000
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeDefaults {
    #[serde(default = "default_boot_window")]
    pub boot_window_ms: u32,
    #[serde(default)]
    pub address: Option<u8>,
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default = "default_preserve_nvm")]
    pub preserve_nvm: bool,
    /// Klipper-style safe startup pin specs (e.g. `"!PA9"`, `"PB1"`, `"^PB12"`).
    #[serde(default)]
    pub initial_safe_pins: Vec<String>,
    #[serde(default)]
    pub mailbox_address: Option<u32>,
    #[serde(default)]
    pub mailbox_magic: Option<u64>,
}

impl Default for RuntimeDefaults {
    fn default() -> Self {
        Self {
            boot_window_ms: default_boot_window(),
            address: None,
            bitrate: None,
            preserve_nvm: default_preserve_nvm(),
            initial_safe_pins: Vec::new(),
            mailbox_address: None,
            mailbox_magic: None,
        }
    }
}

/// Unified `[memory]` section matching `barefoc.toml` and `bareboot.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetMemoryConfig {
    #[serde(default)]
    pub flash_origin: Option<u32>,
    #[serde(default)]
    pub flash_size: Option<u32>,
    #[serde(default)]
    pub ram_origin: Option<u32>,
    #[serde(default)]
    pub ram_size: Option<u32>,
    #[serde(default)]
    pub bootloader_origin: Option<u32>,
    #[serde(default)]
    pub bootloader_size: Option<u32>,
    #[serde(default)]
    pub app_origin: Option<u32>,
    #[serde(default)]
    pub app_size: Option<u32>,
    #[serde(default)]
    pub nvm_origin: Option<u32>,
    #[serde(default)]
    pub nvm_size: Option<u32>,
    #[serde(default)]
    pub page_size: Option<u32>,
}

/// Unified `[board]` section matching `barefoc.cfg` and `bareboot.cfg`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetBoardConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mcu: String,
    #[serde(default)]
    pub family: String,
    #[serde(default = "default_system_clock")]
    pub system_clock_hz: u32,
    #[serde(default)]
    pub initial_pins: Vec<String>,
}

impl Default for TargetBoardConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            mcu: "stm32f103".to_string(),
            family: "stm32f1".to_string(),
            system_clock_hz: default_system_clock(),
            initial_pins: Vec::new(),
        }
    }
}

fn default_role_target() -> String {
    "target".to_string()
}

/// Semantic `[communication.<name>]` port configuration matching `barefoc.toml` and `bareboot.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetCommunicationPortConfig {
    pub protocol: String,
    #[serde(default = "default_role_target")]
    pub role: String,
    #[serde(default)]
    pub bootloader: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peripheral: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mux: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mux_address: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_scl_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_sda_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sck_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub miso_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mosi_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_enable_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<u8>,
}

impl TargetCommunicationPortConfig {
    pub fn pins(&self) -> Vec<(&'static str, &str)> {
        let mut out = Vec::new();
        if let Some(p) = self.tx_scl_pin.as_deref() {
            out.push(("tx_scl_pin", p));
        }
        if let Some(p) = self.rx_sda_pin.as_deref() {
            out.push(("rx_sda_pin", p));
        }
        if let Some(p) = self.sck_pin.as_deref() {
            out.push(("sck_pin", p));
        }
        if let Some(p) = self.miso_pin.as_deref() {
            out.push(("miso_pin", p));
        }
        if let Some(p) = self.mosi_pin.as_deref() {
            out.push(("mosi_pin", p));
        }
        if let Some(p) = self.can_enable_pin.as_deref() {
            out.push(("can_enable_pin", p));
        }
        out
    }

    pub fn validate(&self, port_name: &str) -> Result<(), String> {
        let proto = self.protocol.to_ascii_lowercase();
        match proto.as_str() {
            "i3c" | "i2c" | "spi" | "can" | "fdcan" | "uart" | "usb" | "rtt" | "multi" => {}
            other => {
                return Err(format!(
                    "[communication.{port_name}]: unsupported protocol '{other}'"
                ));
            }
        }
        let role = self.role.to_ascii_lowercase();
        match role.as_str() {
            "target" | "master" | "both" => {}
            other => {
                return Err(format!(
                    "[communication.{port_name}]: invalid role '{other}' (expected target, master, or both)"
                ));
            }
        }
        if self.bootloader && role == "master" {
            return Err(format!(
                "[communication.{port_name}]: bootloader = true is only valid when role is 'target' or 'both'"
            ));
        }
        if matches!(proto.as_str(), "uart" | "can" | "fdcan") && self.bitrate.is_none() {
            return Err(format!(
                "[communication.{port_name}]: bitrate is required for async protocol '{proto}'"
            ));
        }
        Ok(())
    }
}

pub fn validate_communication_ports(
    ports: &BTreeMap<String, TargetCommunicationPortConfig>,
) -> Result<(), String> {
    let mut claimed: BTreeMap<String, String> = BTreeMap::new();
    for (port_name, port) in ports {
        port.validate(port_name)?;
        for (field_name, raw_pin) in port.pins() {
            let (_, _, _, base) = strip_klipper_modifiers(raw_pin);
            let pin = base.to_ascii_uppercase();
            if pin.is_empty() {
                continue;
            }
            if let Some(prev_port) = claimed.insert(pin.clone(), port_name.clone()) {
                return Err(format!(
                    "Pin conflict: GPIO pin {pin} ({field_name}) in [communication.{port_name}] is already claimed by [communication.{prev_port}]"
                ));
            }
        }
    }
    Ok(())
}

/// Unified `[bootloader]` section matching `barefoc.toml` and `bareboot.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetBootloaderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(rename = "type", default = "default_bootloader_type")]
    pub bootloader_type: String,
    #[serde(default = "default_boot_window")]
    pub boot_window_ms: u32,
    #[serde(default = "default_preserve_nvm")]
    pub preserve_nvm: bool,
    #[serde(default)]
    pub initial_safe_pins: Vec<String>,
    #[serde(default)]
    pub status_led: Option<String>,
    #[serde(default)]
    pub mailbox_address: Option<u32>,
    #[serde(default)]
    pub mailbox_magic: Option<u64>,
}

impl Default for TargetBootloaderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bootloader_type: default_bootloader_type(),
            boot_window_ms: default_boot_window(),
            preserve_nvm: default_preserve_nvm(),
            initial_safe_pins: Vec::new(),
            status_led: None,
            mailbox_address: None,
            mailbox_magic: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetConfig {
    pub target: String,
    pub transport: String,
    #[serde(default)]
    pub board: TargetBoardConfig,
    #[serde(default)]
    pub communication: BTreeMap<String, TargetCommunicationPortConfig>,
    #[serde(default)]
    pub bootloader: TargetBootloaderConfig,
    #[serde(default)]
    pub runtime_defaults: RuntimeDefaults,
    #[serde(default)]
    pub memory: TargetMemoryConfig,
}

impl TargetConfig {
    /// Returns all `[communication.<name>]` ports marked `bootloader = true`.
    pub fn bootloader_ports(&self) -> Vec<(&str, &TargetCommunicationPortConfig)> {
        self.communication
            .iter()
            .filter(|(_, p)| p.bootloader)
            .map(|(k, v)| (k.as_str(), v))
            .collect()
    }

    /// Returns `true` when 2+ distinct-pin `bootloader = true` ports require `MultiTransportArbiter`.
    pub fn uses_multi_transport_arbiter(&self) -> bool {
        self.bootloader_ports().len() >= 2
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.target.trim().is_empty() {
            return Err("target must not be empty".to_string());
        }
        match self.transport.as_str() {
            "can" | "fdcan" | "i2c" | "i3c" | "uart" | "usb" | "multi" => {}
            other => return Err(format!("unsupported transport: {other}")),
        }
        if self.runtime_defaults.boot_window_ms < 50 {
            return Err("boot_window_ms must be at least 50".to_string());
        }
        validate_communication_ports(&self.communication)?;
        Ok(())
    }

    pub fn to_bareboot_config(&self) -> BarebootConfig {
        BarebootConfig {
            target: self.target.clone(),
            transport: self.transport.clone(),
            boot_window_ms: self.runtime_defaults.boot_window_ms,
        }
    }
}

type CfgSection = BTreeMap<String, String>;

fn strip_cfg_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_ws = true;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                prev_ws = false;
            }
            '"' if !in_single => {
                in_double = !in_double;
                prev_ws = false;
            }
            '#' | ';' if !in_single && !in_double && prev_ws => {
                return line[..idx].trim_end();
            }
            c if c.is_whitespace() => prev_ws = true,
            _ => prev_ws = false,
        }
    }
    line.trim_end()
}

fn unquote_cfg_str(raw: &str) -> &str {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_klipper_sections(
    text: &str,
) -> Result<(BTreeMap<String, CfgSection>, BTreeMap<String, BTreeMap<String, CfgSection>>), String>
{
    let mut unnamed: BTreeMap<String, CfgSection> = BTreeMap::new();
    let mut named: BTreeMap<String, BTreeMap<String, CfgSection>> = BTreeMap::new();
    let mut cur_sec: Option<(String, Option<String>)> = None;
    let mut last_key: Option<String> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let stripped = strip_cfg_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            if !trimmed.ends_with(']') {
                return Err(format!("Line {line_no}: unclosed section header `{trimmed}`"));
            }
            let inner = trimmed[1..trimmed.len() - 1].trim();
            if inner.is_empty() {
                return Err(format!("Line {line_no}: empty section header"));
            }
            let parsed = if let Some((s, n)) = inner.split_once(char::is_whitespace) {
                (s.trim().to_string(), Some(n.trim().to_string()))
            } else if let Some((s, n)) = inner.split_once('.') {
                (s.trim().to_string(), Some(n.trim().to_string()))
            } else {
                (inner.to_string(), None)
            };
            cur_sec = Some(parsed);
            last_key = None;
            continue;
        }

        let is_indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
        if is_indented && !trimmed.contains(':') {
            if let (Some((s, n)), Some(k)) = (&cur_sec, &last_key) {
                let target = if let Some(sub) = n {
                    named.entry(s.clone()).or_default().entry(sub.clone()).or_default()
                } else {
                    unnamed.entry(s.clone()).or_default()
                };
                if let Some(prev) = target.get_mut(k) {
                    if !prev.is_empty() {
                        prev.push(' ');
                    }
                    prev.push_str(trimmed);
                }
                continue;
            }
        }

        let Some((s, n)) = &cur_sec else {
            return Err(format!("Line {line_no}: key-value pair outside of any [section]"));
        };
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(format!("Line {line_no}: expected `key: value`, found `{trimmed}`"));
        };
        let key = k.trim().to_string();
        let val = unquote_cfg_str(v).to_string();
        let target = if let Some(sub) = n {
            named.entry(s.clone()).or_default().entry(sub.clone()).or_default()
        } else {
            unnamed.entry(s.clone()).or_default()
        };
        target.insert(key.clone(), val);
        last_key = Some(key);
    }

    Ok((unnamed, named))
}

fn parse_u32_str(s: &str) -> Option<u32> {
    let t = unquote_cfg_str(s);
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u32>().ok()
    }
}

fn parse_u64_str(s: &str) -> Option<u64> {
    let t = unquote_cfg_str(s);
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

fn parse_u8_str(s: &str) -> Option<u8> {
    parse_u32_str(s).map(|v| v as u8)
}

fn parse_bool_str(s: &str) -> Option<bool> {
    let t = unquote_cfg_str(s);
    if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if t.eq_ignore_ascii_case("false") || t.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

fn parse_cfg_pin_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw)
        .trim();
    if inner.is_empty() {
        return Vec::new();
    }
    inner
        .split(',')
        .map(unquote_cfg_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn strip_klipper_modifiers(spec: &str) -> (bool, bool, bool, &str) {
    let mut rest = spec.trim();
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
    (inverted, pull_up, pull_down, rest.trim())
}

fn push_unique_pin(out: &mut Vec<String>, seen: &mut Vec<String>, spec: String, base_pin: &str) {
    let key = base_pin.to_ascii_uppercase();
    if !key.is_empty() && !seen.contains(&key) {
        seen.push(key);
        out.push(spec);
    }
}

/// Auto-derive Klipper-style safe startup pins from `[gate_driver]`.
fn derive_safe_pins_from_gate_driver(gd: &CfgSection) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = Vec::new();

    for key in [
        "sleep_pin",
        "enable_pin",
        "en_pin",
        "pwm_pin",
        "high_pwm_pin",
        "low_pwm_pin",
        "inl_a",
        "inl_b",
        "inl_c",
        "inh_a",
        "inh_b",
        "inh_c",
    ] {
        if let Some(raw) = gd.get(key) {
            for entry in parse_cfg_pin_list(raw) {
                let (inverted, _pu, _pd, base) = strip_klipper_modifiers(&entry);
                if base.is_empty() {
                    continue;
                }
                let safe_spec = if inverted {
                    base.to_string()
                } else {
                    format!("!{base}")
                };
                push_unique_pin(&mut out, &mut seen, safe_spec, base);
            }
        }
    }

    if let Some(raw) = gd.get("cs_pin") {
        let (inverted, _pu, _pd, base) = strip_klipper_modifiers(raw);
        if !base.is_empty() {
            let safe_spec = if inverted {
                base.to_string()
            } else {
                format!("!{base}")
            };
            push_unique_pin(&mut out, &mut seen, safe_spec, base);
        }
    }

    if let Some(raw) = gd.get("fault_pin") {
        let (_inv, pull_up, pull_down, base) = strip_klipper_modifiers(raw);
        if !base.is_empty() {
            if pull_up {
                push_unique_pin(&mut out, &mut seen, format!("^{base}"), base);
            } else if pull_down {
                push_unique_pin(&mut out, &mut seen, format!("~{base}"), base);
            }
        }
    }

    out
}

fn merge_initial_pins(derived: Vec<String>, explicit: &[String]) -> Vec<String> {
    let mut out = derived;
    for exp in explicit {
        let (_, _, _, exp_base) = strip_klipper_modifiers(exp);
        let key = exp_base.to_ascii_uppercase();
        if key.is_empty() {
            continue;
        }
        if let Some(pos) = out.iter().position(|d| {
            let (_, _, _, b) = strip_klipper_modifiers(d);
            b.to_ascii_uppercase() == key
        }) {
            out[pos] = exp.clone();
        } else {
            out.push(exp.clone());
        }
    }
    out
}

/// Unified Klipper `.cfg` parser for both `bareboot.cfg` and `barefoc.cfg` using `[board]`,
/// `[memory]`, `[communication <name>]`, `[bootloader]`, and optional `[gate_driver]`.
pub fn parse_target_config(text: &str) -> Result<TargetConfig, String> {
    let (unnamed, named) = parse_klipper_sections(text)?;

    let board_table = unnamed
        .get("board")
        .ok_or_else(|| "missing [board] section".to_string())?;
    let comm_table = named.get("communication");
    let bl_table = unnamed.get("bootloader");
    let mem_table = unnamed.get("memory");
    let gd_table = unnamed.get("gate_driver");

    let explicit_initial_pins = board_table
        .get("initial_pins")
        .map(|s| parse_cfg_pin_list(s))
        .unwrap_or_default();

    let board = TargetBoardConfig {
        name: board_table.get("name").cloned().unwrap_or_default(),
        mcu: board_table.get("mcu").cloned().unwrap_or_default(),
        family: board_table.get("family").cloned().unwrap_or_default(),
        system_clock_hz: board_table
            .get("system_clock_hz")
            .and_then(|s| parse_u32_str(s))
            .unwrap_or_else(default_system_clock),
        initial_pins: explicit_initial_pins.clone(),
    };

    let target = if !board.mcu.is_empty() {
        board.mcu.clone()
    } else if !board.family.is_empty() {
        board.family.clone()
    } else {
        board.name.clone()
    };

    let mut communication: BTreeMap<String, TargetCommunicationPortConfig> = BTreeMap::new();
    if let Some(comm) = comm_table {
        for (port_name, port_tbl) in comm {
            let protocol = port_tbl
                .get("protocol")
                .cloned()
                .ok_or_else(|| format!("[communication {port_name}]: missing 'protocol'"))?;
            let role = port_tbl
                .get("role")
                .cloned()
                .unwrap_or_else(|| "target".to_string());
            let bootloader = port_tbl
                .get("bootloader")
                .and_then(|s| parse_bool_str(s))
                .unwrap_or(false);
            let port = TargetCommunicationPortConfig {
                protocol,
                role,
                bootloader,
                bitrate: port_tbl.get("bitrate").and_then(|s| parse_u32_str(s)),
                peripheral: port_tbl.get("peripheral").cloned(),
                mux: port_tbl.get("mux").cloned(),
                mux_address: port_tbl.get("mux_address").and_then(|s| parse_u8_str(s)),
                tx_scl_pin: port_tbl.get("tx_scl_pin").cloned(),
                rx_sda_pin: port_tbl.get("rx_sda_pin").cloned(),
                sck_pin: port_tbl.get("sck_pin").cloned(),
                miso_pin: port_tbl.get("miso_pin").cloned(),
                mosi_pin: port_tbl.get("mosi_pin").cloned(),
                can_enable_pin: port_tbl.get("can_enable_pin").cloned(),
                address: port_tbl.get("address").and_then(|s| parse_u8_str(s)),
            };
            communication.insert(port_name.clone(), port);
        }
    }

    let bl_ports: Vec<&TargetCommunicationPortConfig> =
        communication.values().filter(|p| p.bootloader).collect();
    let (transport, primary_port) = if bl_ports.len() >= 2 {
        ("multi".to_string(), bl_ports.first().copied())
    } else if let Some(p) = bl_ports.first().copied() {
        (p.protocol.to_ascii_lowercase(), Some(p))
    } else {
        let host_p = communication
            .get("host")
            .or_else(|| {
                communication.values().find(|p| {
                    let r = p.role.to_ascii_lowercase();
                    r == "target" || r == "both"
                })
            })
            .or_else(|| communication.values().next());
        let tr = host_p
            .map(|p| p.protocol.to_ascii_lowercase())
            .unwrap_or_else(|| "can".to_string());
        (tr, host_p)
    };
    let primary_address = primary_port.and_then(|p| p.address);
    let primary_bitrate = primary_port.and_then(|p| p.bitrate);

    let boot_window_ms = bl_table
        .and_then(|b| b.get("boot_window_ms"))
        .and_then(|s| parse_u32_str(s))
        .unwrap_or_else(default_boot_window);
    let preserve_nvm = bl_table
        .and_then(|b| b.get("preserve_nvm"))
        .and_then(|s| parse_bool_str(s))
        .unwrap_or_else(default_preserve_nvm);
    let derived_pins = gd_table
        .map(derive_safe_pins_from_gate_driver)
        .unwrap_or_default();
    let initial_safe_pins = merge_initial_pins(derived_pins, &explicit_initial_pins);

    let bootloader = TargetBootloaderConfig {
        enabled: bl_table
            .and_then(|b| b.get("enabled"))
            .and_then(|s| parse_bool_str(s))
            .unwrap_or(true),
        bootloader_type: bl_table
            .and_then(|b| b.get("type"))
            .cloned()
            .unwrap_or_else(|| "bareboot".to_string()),
        boot_window_ms,
        preserve_nvm,
        initial_safe_pins: initial_safe_pins.clone(),
        status_led: bl_table.and_then(|b| b.get("status_led")).cloned(),
        mailbox_address: bl_table
            .and_then(|b| b.get("mailbox_address"))
            .and_then(|s| parse_u32_str(s)),
        mailbox_magic: bl_table
            .and_then(|b| b.get("mailbox_magic"))
            .and_then(|s| parse_u64_str(s)),
    };

    let memory = if let Some(mem) = mem_table {
        TargetMemoryConfig {
            flash_origin: mem.get("flash_origin").and_then(|s| parse_u32_str(s)),
            flash_size: mem.get("flash_size").and_then(|s| parse_u32_str(s)),
            ram_origin: mem.get("ram_origin").and_then(|s| parse_u32_str(s)),
            ram_size: mem.get("ram_size").and_then(|s| parse_u32_str(s)),
            bootloader_origin: mem.get("bootloader_origin").and_then(|s| parse_u32_str(s)),
            bootloader_size: mem.get("bootloader_size").and_then(|s| parse_u32_str(s)),
            app_origin: mem.get("app_origin").and_then(|s| parse_u32_str(s)),
            app_size: mem.get("app_size").and_then(|s| parse_u32_str(s)),
            nvm_origin: mem.get("nvm_origin").and_then(|s| parse_u32_str(s)),
            nvm_size: mem.get("nvm_size").and_then(|s| parse_u32_str(s)),
            page_size: mem.get("page_size").and_then(|s| parse_u32_str(s)),
        }
    } else {
        TargetMemoryConfig::default()
    };

    let cfg = TargetConfig {
        target,
        transport,
        board,
        communication: communication.clone(),
        bootloader: bootloader.clone(),
        runtime_defaults: RuntimeDefaults {
            boot_window_ms,
            address: primary_address,
            bitrate: primary_bitrate,
            preserve_nvm,
            initial_safe_pins,
            mailbox_address: bootloader.mailbox_address,
            mailbox_magic: bootloader.mailbox_magic,
        },
        memory,
    };
    cfg.validate()?;
    Ok(cfg)
}

fn resolve_config_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        let foc = path.join("barefoc.cfg");
        if foc.exists() {
            return Some(foc);
        }
        let boot = path.join("bareboot.cfg");
        if boot.exists() {
            return Some(boot);
        }
    }
    None
}

/// Load TargetConfig supporting both `bareboot.cfg` and `barefoc.cfg` files or directories.
pub fn load_target_config(path: &Path) -> Result<TargetConfig, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(TargetConfig {
            target: "stm32f103".to_string(),
            transport: "can".to_string(),
            board: TargetBoardConfig::default(),
            communication: BTreeMap::new(),
            bootloader: TargetBootloaderConfig::default(),
            runtime_defaults: RuntimeDefaults::default(),
            memory: TargetMemoryConfig::default(),
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let target_file = resolve_config_file(path).unwrap_or_else(|| path.to_path_buf());
        if !target_file.exists() {
            return Ok(TargetConfig {
                target: "stm32f103".to_string(),
                transport: "can".to_string(),
                board: TargetBoardConfig::default(),
                communication: BTreeMap::new(),
                bootloader: TargetBootloaderConfig::default(),
                runtime_defaults: RuntimeDefaults::default(),
                memory: TargetMemoryConfig::default(),
            });
        }
        let text = fs::read_to_string(&target_file).map_err(|e| e.to_string())?;
        parse_target_config(&text)
    }
}

pub fn save_target_config(path: &Path, config: &TargetConfig) -> Result<(), String> {
    config.validate()?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let target_file = if path.is_dir() {
            path.join("bareboot.cfg")
        } else {
            path.to_path_buf()
        };
        let mut text = String::new();
        text.push_str("[board]\n");
        if !config.board.name.is_empty() {
            text.push_str(&format!("name: {}\n", config.board.name));
        }
        text.push_str(&format!("mcu: {}\n", config.board.mcu));
        text.push_str(&format!("family: {}\n", config.board.family));
        text.push_str(&format!("system_clock_hz: {}\n", config.board.system_clock_hz));
        if !config.board.initial_pins.is_empty() {
            text.push_str(&format!("initial_pins: {}\n", config.board.initial_pins.join(", ")));
        }
        for (name, port) in &config.communication {
            text.push_str(&format!("\n[communication {name}]\n"));
            text.push_str(&format!("protocol: {}\n", port.protocol));
            text.push_str(&format!("role: {}\n", port.role));
            text.push_str(&format!("bootloader: {}\n", port.bootloader));
            if let Some(b) = port.bitrate {
                text.push_str(&format!("bitrate: {b}\n"));
            }
            if let Some(a) = port.address {
                text.push_str(&format!("address: 0x{a:X}\n"));
            }
        }
        text.push_str("\n[bootloader]\n");
        text.push_str(&format!("enabled: {}\n", config.bootloader.enabled));
        text.push_str(&format!("type: {}\n", config.bootloader.bootloader_type));
        text.push_str(&format!("boot_window_ms: {}\n", config.bootloader.boot_window_ms));
        text.push_str(&format!("preserve_nvm: {}\n", config.bootloader.preserve_nvm));
        if let Some(parent) = target_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        craft_atomic::atomic_write(&target_file, text.as_bytes()).map_err(|e| e.to_string())
    }
}

pub fn load_config(path: &Path) -> Result<BarebootConfig, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        return Ok(BarebootConfig {
            target: "stm32f103".to_string(),
            transport: "can".to_string(),
            boot_window_ms: 250,
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let cfg = load_target_config(path)?;
        Ok(cfg.to_bareboot_config())
    }
}

pub fn save_config(path: &Path, config: &BarebootConfig) -> Result<(), String> {
    config.validate().map_err(|e| e.to_string())?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let bitrate_line = if matches!(config.transport.as_str(), "uart" | "can" | "fdcan") {
            "bitrate: 250000\n"
        } else {
            ""
        };
        let text = format!(
            "[board]\nmcu: {}\n\n[communication host]\nprotocol: {}\nrole: target\nbootloader: true\n{bitrate_line}\n[bootloader]\nboot_window_ms: {}\n",
            config.target, config.transport, config.boot_window_ms
        );
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        craft_atomic::atomic_write(path, text.as_bytes()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn round_trip_bareboot_config() {
        let dir = env::temp_dir().join("bareboot-engine-cfg-test-roundtrip");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bareboot.cfg");
        let cfg = BarebootConfig {
            target: "stm32g0".to_string(),
            transport: "can".to_string(),
            boot_window_ms: 250,
        };
        save_config(&path, &cfg).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(cfg, loaded);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_default_when_missing() {
        let path = Path::new("/nonexistent/bareboot.cfg");
        let cfg = load_config(path).unwrap();
        assert_eq!(cfg.boot_window_ms, 250);
        assert_eq!(cfg.target, "stm32f103");
    }

    #[test]
    fn parse_unified_bareboot_cfg_sections() {
        let cfg_str = r#"
[board]
name: custom-h503
mcu: stm32h503kbu6
family: stm32h5
system_clock_hz: 250000000
initial_pins: !PB15, !PB1, !PB0, !PA7

[memory]
flash_origin: 0x08000000
flash_size: 131072
bootloader_origin: 0x08000000
bootloader_size: 8192
app_origin: 0x08002000
app_size: 114688
nvm_origin: 0x0801E000
nvm_size: 8192
page_size: 8192

[communication host]
protocol: i2c
role: target
bootloader: true
address: 0x30
bitrate: 1000000

[bootloader]
enabled: true
type: bareboot
boot_window_ms: 300
preserve_nvm: true
mailbox_address: 0x20007FE0
mailbox_magic: 0x5984E3FA6CA1589B
"#;

        let cfg = parse_target_config(cfg_str).unwrap();
        assert_eq!(cfg.target, "stm32h503kbu6");
        assert_eq!(cfg.transport, "i2c");
        assert_eq!(cfg.runtime_defaults.boot_window_ms, 300);
        assert_eq!(cfg.runtime_defaults.address, Some(0x30));
        assert_eq!(cfg.runtime_defaults.bitrate, Some(1_000_000));
        assert!(cfg.runtime_defaults.preserve_nvm);
        assert_eq!(
            cfg.runtime_defaults.initial_safe_pins,
            vec!["!PB15", "!PB1", "!PB0", "!PA7"]
        );
        assert_eq!(cfg.memory.flash_origin, Some(0x08000000));
        assert_eq!(cfg.memory.app_origin, Some(0x08002000));
        assert_eq!(cfg.memory.app_size, Some(114688));
        assert_eq!(cfg.memory.page_size, Some(8192));
    }

    #[test]
    fn auto_derive_and_override_safe_pins_from_barefoc_gate_driver() {
        let cfg_str = r#"
[board]
name: fishyservo-stm32h5
mcu: stm32h503kbu6
family: stm32h5
system_clock_hz: 250000000
initial_pins: PA9, ^!PC13

[memory]
flash_origin: 0x08000000
flash_size: 131072
bootloader_size: 8192
app_origin: 0x08002000
app_size: 106496
nvm_origin: 0x0801C000

[communication host]
protocol: i3c
role: target
bootloader: true
address: 0x40
bitrate: 1000000

[bootloader]
enabled: true
type: bareboot
boot_window_ms: 250

[gate_driver]
driver_type: drv8411a
sleep_pin: PA9
enable_pin: !PB1
inl_a: PB5
inl_b: PB15
inl_c: PA7
inh_a: PA15
inh_b: PA8
inh_c: PA6
fault_pin: ^!PB12
"#;
        let cfg = parse_target_config(cfg_str).unwrap();
        assert_eq!(cfg.target, "stm32h503kbu6");
        assert_eq!(cfg.transport, "i3c");
        assert_eq!(cfg.memory.flash_origin, Some(0x0800_0000));
        assert_eq!(cfg.memory.app_origin, Some(0x0800_2000));
        assert_eq!(cfg.memory.app_size, Some(106_496));
        assert_eq!(cfg.memory.nvm_origin, Some(0x0801_C000));
        assert_eq!(
            cfg.runtime_defaults.initial_safe_pins,
            vec![
                "PA9", "PB1", "!PB5", "!PB15", "!PA7", "!PA15", "!PA8", "!PA6", "^PB12", "^!PC13"
            ]
        );
    }

    #[test]
    fn load_target_config_from_directory() {
        let dir = env::temp_dir().join("bareboot-engine-dir-cfg-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let foc_file = dir.join("barefoc.cfg");
        let text = r#"
[board]
mcu: stm32h503
family: stm32h5

[communication host]
protocol: multi
role: target
bootloader: true

[bootloader]
boot_window_ms: 250
"#;
        fs::write(&foc_file, text).unwrap();

        let cfg = load_target_config(&dir).unwrap();
        assert_eq!(cfg.target, "stm32h503");
        assert_eq!(cfg.transport, "multi");
        assert_eq!(cfg.bootloader.status_led, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_bootloader_status_led() {
        let cfg_str = r#"
[board]
mcu: stm32h503kbu6
family: stm32h5

[communication host]
protocol: i3c
role: target
bootloader: true

[bootloader]
boot_window_ms: 250
status_led: !PA1
"#;
        let cfg = parse_target_config(cfg_str).unwrap();
        assert_eq!(cfg.bootloader.status_led.as_deref(), Some("!PA1"));
    }

    #[test]
    fn rejects_pin_conflict_and_selects_multi_transport_arbiter() {
        let conflict_cfg = r#"
[board]
mcu: stm32h503kbu6
family: stm32h5

[communication uart0]
protocol: uart
role: target
bootloader: true
tx_scl_pin: PB6
rx_sda_pin: PB7
bitrate: 250000

[communication i2c0]
protocol: i2c
role: target
bootloader: true
tx_scl_pin: PB6
rx_sda_pin: PB7
address: 0x30
"#;
        let err = parse_target_config(conflict_cfg).unwrap_err();
        assert!(err.contains("Pin conflict"), "got: {err}");

        let multi_cfg = r#"
[board]
mcu: stm32h503kbu6
family: stm32h5

[communication can0]
protocol: can
role: target
bootloader: true
tx_scl_pin: PB9
rx_sda_pin: PB8
bitrate: 1000000

[communication uart0]
protocol: uart
role: target
bootloader: true
tx_scl_pin: PA2
rx_sda_pin: PA3
bitrate: 250000
"#;
        let cfg = parse_target_config(multi_cfg).unwrap();
        assert_eq!(cfg.transport, "multi");
        assert!(cfg.uses_multi_transport_arbiter());
        assert_eq!(cfg.bootloader_ports().len(), 2);
    }
}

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
    /// Optional RS-485 direction-enable pin (`DE` tied to `/RE`, `!` for
    /// active-low) for `protocol: uart-multibus` ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub de_pin: Option<String>,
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
        if let Some(p) = self.de_pin.as_deref() {
            out.push(("de_pin", p));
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
            "i3c" | "i2c" | "spi" | "can" | "fdcan" | "uart" | "uart-multibus" | "usb" | "rtt" | "multi" => {}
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
        if proto == "uart-multibus" {
            let has_split = self.tx_scl_pin.is_some() && self.rx_sda_pin.is_some();
            if self.de_pin.is_some() {
                // RS-485 half-duplex: a TX/RX pair is sufficient with DE; the
                // DOWN/UP split pair maps onto the same fields.
                if !has_split {
                    return Err(format!(
                        "[communication.{port_name}]: protocol 'uart-multibus' with 'de_pin' requires 'tx_pin' + 'rx_pin' (or 'down_pin' + 'up_pin')"
                    ));
                }
            } else if !has_split {
                return Err(format!(
                    "[communication.{port_name}]: protocol 'uart-multibus' requires 'down_pin' + 'up_pin' (or 'tx_pin' + 'rx_pin')"
                ));
            }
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
            let base = bare_bsp::PinSpec::parse(raw_pin).pin;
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

/// Unified `[bootloader]` section matching `barefoc.cfg` and `bareboot.cfg`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetBootloaderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_boot_window")]
    pub boot_window_ms: u32,
    #[serde(default = "default_preserve_nvm")]
    pub preserve_nvm: bool,
    #[serde(default)]
    pub initial_safe_pins: Vec<String>,
    #[serde(default)]
    pub universal_led: Option<String>,
    #[serde(default)]
    pub power_led: Option<String>,
    #[serde(default)]
    pub comm_led: Option<String>,
    #[serde(default)]
    pub mailbox_address: Option<u32>,
    #[serde(default)]
    pub mailbox_magic: Option<u64>,
}

impl Default for TargetBootloaderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            boot_window_ms: default_boot_window(),
            preserve_nvm: default_preserve_nvm(),
            initial_safe_pins: Vec::new(),
            universal_led: None,
            power_led: None,
            comm_led: None,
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

fn map_comm_ports(
    src: &BTreeMap<String, bare_bsp::CommunicationPortConfig>,
) -> BTreeMap<String, TargetCommunicationPortConfig> {
    src.iter()
        .map(|(name, p)| {
            (
                name.clone(),
                TargetCommunicationPortConfig {
                    protocol: p.protocol.clone(),
                    role: p.role.clone(),
                    bootloader: p.bootloader,
                    bitrate: p.bitrate,
                    peripheral: p.peripheral.clone(),
                    mux: p.mux.clone(),
                    mux_address: p.mux_address,
                    tx_scl_pin: p
                        .tx_pin
                        .as_ref()
                        .or(p.scl_pin.as_ref())
                        .map(|pin| pin.to_klipper_string()),
                    rx_sda_pin: p
                        .rx_pin
                        .as_ref()
                        .or(p.sda_pin.as_ref())
                        .map(|pin| pin.to_klipper_string()),
                    de_pin: p.de_pin.as_ref().map(|pin| pin.to_klipper_string()),
                    sck_pin: p.sck_pin.as_ref().map(|pin| pin.to_klipper_string()),
                    miso_pin: p.miso_pin.as_ref().map(|pin| pin.to_klipper_string()),
                    mosi_pin: p.mosi_pin.as_ref().map(|pin| pin.to_klipper_string()),
                    can_enable_pin: p.can_enable_pin.as_ref().map(|pin| pin.to_klipper_string()),
                    address: p.address,
                },
            )
        })
        .collect()
}

fn select_primary_transport(
    communication: &BTreeMap<String, TargetCommunicationPortConfig>,
) -> (String, Option<u8>, Option<u32>) {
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
    (
        transport,
        primary_port.and_then(|p| p.address),
        primary_port.and_then(|p| p.bitrate),
    )
}

/// Unified Klipper `.cfg` parser for both `bareboot.cfg` and `barefoc.cfg` backed by `bare-bsp`.
pub fn parse_target_config(text: &str) -> Result<TargetConfig, String> {
    let is_foc_cfg = text.contains("[gate_driver")
        || text.contains("[sensor")
        || text.contains("[safety]")
        || text.contains("[defaults]");

    let (board_info, comm_src, bl, mem, initial_safe_pins) = if is_foc_cfg {
        let foc = bare_bsp::parse_barefoc_cfg(text)?;
        let resolved: Vec<String> = foc
            .resolved_initial_pins()
            .into_iter()
            .map(|r| r.spec.to_klipper_string())
            .collect();
        let raw_mem = bare_bsp::RawMemoryLayout {
            flash_origin: Some(foc.memory.flash_origin),
            flash_size: Some(foc.memory.flash_size),
            ram_origin: Some(foc.memory.ram_origin),
            ram_size: Some(foc.memory.ram_size),
            bootloader_origin: foc.memory.bootloader_origin,
            bootloader_size: foc.memory.bootloader_size,
            app_origin: Some(foc.memory.app_origin),
            app_size: Some(foc.memory.app_size),
            nvm_origin: foc.memory.nvm_origin,
            nvm_size: foc.memory.nvm_size,
            page_size: foc.memory.page_size,
        };
        (foc.board, foc.communication, foc.bootloader, raw_mem, resolved)
    } else {
        let boot = bare_bsp::parse_bareboot_cfg(text)?;
        let pins: Vec<String> = boot
            .board
            .initial_pins
            .iter()
            .map(|p| p.to_klipper_string())
            .collect();
        (boot.board, boot.communication, boot.bootloader, boot.memory, pins)
    };

    let explicit_initial_pins: Vec<String> = board_info
        .initial_pins
        .iter()
        .map(|p| p.to_klipper_string())
        .collect();

    let universal_led = board_info.universal_led.as_ref().map(|p| p.to_klipper_string());
    let power_led = board_info.power_led.as_ref().map(|p| p.to_klipper_string());
    let comm_led = board_info.comm_led.as_ref().map(|p| p.to_klipper_string());

    let board = TargetBoardConfig {
        name: board_info.name,
        mcu: board_info.mcu,
        family: board_info.family,
        system_clock_hz: if board_info.system_clock_hz == 0 {
            default_system_clock()
        } else {
            board_info.system_clock_hz
        },
        initial_pins: explicit_initial_pins,
    };

    let target = if !board.mcu.is_empty() {
        board.mcu.clone()
    } else if !board.family.is_empty() {
        board.family.clone()
    } else {
        board.name.clone()
    };

    let communication = map_comm_ports(&comm_src);
    let (transport, primary_address, primary_bitrate) = select_primary_transport(&communication);

    let bootloader = TargetBootloaderConfig {
        enabled: bl.enabled,
        boot_window_ms: bl.boot_window_ms,
        preserve_nvm: bl.preserve_nvm,
        initial_safe_pins: initial_safe_pins.clone(),
        universal_led,
        power_led,
        comm_led,
        mailbox_address: bl.mailbox_address,
        mailbox_magic: bl.mailbox_magic,
    };

    let memory = TargetMemoryConfig {
        flash_origin: mem.flash_origin,
        flash_size: mem.flash_size,
        ram_origin: mem.ram_origin,
        ram_size: mem.ram_size,
        bootloader_origin: mem.bootloader_origin,
        bootloader_size: mem.bootloader_size,
        app_origin: mem.app_origin,
        app_size: mem.app_size,
        nvm_origin: mem.nvm_origin,
        nvm_size: mem.nvm_size,
        page_size: mem.page_size,
    };

    let cfg = TargetConfig {
        target,
        transport,
        board,
        communication,
        bootloader: bootloader.clone(),
        runtime_defaults: RuntimeDefaults {
            boot_window_ms: bootloader.boot_window_ms,
            address: primary_address,
            bitrate: primary_bitrate,
            preserve_nvm: bootloader.preserve_nvm,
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

[communication host]
protocol: i3c
peripheral: I3C2
role: target
bootloader: true
address: 0x40
bitrate: 1000000

[bootloader]
enabled: true
boot_window_ms: 250

[safety]
max_voltage: 12.6

[gate_driver]
type: drv8311
sleep_pin: PB15
en_pin: PB1, PB0, PA7
pwm_pin: PB5, PA9, PA8
fault_pin: ^!PB12

[sensor motor]
type: mt6701_ssi
bus: SPI2
clk_pin: PA12
data_pin: PA15
cs_pin: !PA11
"#;
        let cfg = parse_target_config(cfg_str).unwrap();
        assert_eq!(cfg.target, "stm32h503kbu6");
        assert_eq!(cfg.transport, "i3c");
        assert_eq!(cfg.memory.flash_origin, Some(0x0800_0000));
        assert_eq!(cfg.memory.app_origin, Some(0x0800_4000));
        assert_eq!(cfg.memory.app_size, Some(90_112));
        assert_eq!(cfg.memory.nvm_origin, Some(0x0801_C000));
        assert_eq!(
            cfg.runtime_defaults.initial_safe_pins,
            vec![
                "!PB15", "!PB1", "!PB0", "!PA7", "!PB5", "PA9", "!PA8", "^!PC13"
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
protocol: i2c
role: target
bootloader: true
address: 0x30

[bootloader]
boot_window_ms: 250
"#;
        fs::write(&foc_file, text).unwrap();

        let cfg = load_target_config(&dir).unwrap();
        assert_eq!(cfg.target, "stm32h503");
        assert_eq!(cfg.transport, "i2c");
        assert_eq!(cfg.bootloader.universal_led, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_board_indicator_leds() {
        let cfg_str = r#"
[board]
mcu: stm32h503kbu6
family: stm32h5
universal_led: !PA1
comm_led: !PA0

[communication host]
protocol: i3c
peripheral: I3C2
role: target
bootloader: true

[bootloader]
boot_window_ms: 250
"#;
        let cfg = parse_target_config(cfg_str).unwrap();
        assert_eq!(cfg.bootloader.universal_led.as_deref(), Some("!PA1"));
        assert_eq!(cfg.bootloader.comm_led.as_deref(), Some("!PA0"));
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
tx_pin: PB6
rx_pin: PB7
bitrate: 250000

[communication i2c0]
protocol: i2c
role: target
bootloader: true
scl_pin: PB6
sda_pin: PB7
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

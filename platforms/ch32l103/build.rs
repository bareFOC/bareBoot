//! BareBoot CH32L103 build script.
//!
//! Copies `memory.x` into `OUT_DIR` and resolves the optional RS-485
//! direction-enable pin from `BAREBOOT_DE_PIN` (Klipper syntax, `!` for
//! active-low, e.g. `PA12` or `!PB5`). The resolved `(port, pin, active_low)`
//! tuple is emitted as `de_pin_generated.rs` for `src/multibus.rs`.

use std::env;
use std::fs;
use std::path::Path;

/// Parse a Klipper-style pin such as `PA12` or `!PB5`.
fn parse_pin(spec: &str) -> Option<(char, u8, bool)> {
    let trimmed = spec.trim();
    let active_low = trimmed.starts_with('!');
    let s = trimmed.trim_start_matches(['!', '^', '~']);
    let mut chars = s.chars();
    let mut port = chars.next()?.to_ascii_uppercase();
    if port == 'P' {
        port = chars.next()?.to_ascii_uppercase();
    }
    if !('A'..='D').contains(&port) {
        return None;
    }
    let rest: String = chars.collect();
    let rest = rest.trim_start_matches('_');
    rest.parse::<u8>()
        .ok()
        .filter(|p| *p <= 15)
        .map(|p| (port, p, active_low))
}

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR must be set by cargo");
    let src = Path::new("memory.x");
    let dst = Path::new(&out_dir).join("memory.x");

    fs::copy(src, &dst).expect("failed to copy memory.x into OUT_DIR");
    println!("cargo:rustc-link-search={}", out_dir);
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rerun-if-changed=memory.x");

    // Optional RS-485 DE pin: `None` keeps the split two-wire UP profile.
    let de = env::var("BAREBOOT_DE_PIN").ok().and_then(|raw| {
        let raw = raw.trim().to_string();
        if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(
                parse_pin(&raw)
                    .unwrap_or_else(|| panic!("Invalid Klipper pin in BAREBOOT_DE_PIN: {raw}")),
            )
        }
    });
    let generated = match de {
        Some((port, pin, active_low)) => format!(
            "pub const DE_PIN_CONFIG: Option<(char, u8, bool)> = Some(('{port}', {pin}, {active_low}));\n"
        ),
        None => "pub const DE_PIN_CONFIG: Option<(char, u8, bool)> = None;\n".to_string(),
    };
    fs::write(Path::new(&out_dir).join("de_pin_generated.rs"), generated)
        .expect("failed to write de_pin_generated.rs");

    println!("cargo:rerun-if-env-changed=BAREBOOT_DE_PIN");
}

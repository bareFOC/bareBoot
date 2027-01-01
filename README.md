# BareBoot

A Katapult-compatible bootloader, targeting STM32, CH32, RP, and WCH-compatible MCUs. Supporting interfaces include CAN, USB, UART, I2C, and I3C (availability depends on the selected target).

## Supported Devices

Legend: `[x]` verified on hardware, `[~]` supported / in progress, `[ ]` pending, `[-]` not available for this family.

### STM32

| MCU family | USB | UART | I2C | I3C | CAN |
|---|---:|---:|---:|---:|---:|
| STM32F0 | [~] | [~] | [~] | [-] | [ ] |
| STM32F1 | [~] | [x] | [~] | [-] | [~] |
| STM32F2 | [~] | [~] | [~] | [-] | [~] |
| STM32F4 | [~] | [~] | [~] | [-] | [~] |
| STM32F7 | [~] | [~] | [~] | [-] | [~] |
| STM32G0 | [ ] | [~] | [~] | [~] | [~] |
| STM32G431 | [~] | [~] | [~] | [-] | [~] |
| STM32H5 | [~] | [x] | [x] | [~] | [~] |
| STM32H7 | [~] | [~] | [~] | [~] | [~] |
| STM32L4/L5 | [~] | [~] | [~] | [ ] | [~] |
| STM32U5 | [~] | [~] | [~] | [~] | [~] |

### WCH (CH32 / CH57x / CH58x / CH59x / CH64x)

| MCU family | USB | UART | I2C | I3C | CAN |
|---|---:|---:|---:|---:|---:|
| CH32F1 family | [ ] | [~] | [ ] | [-] | [ ] |
| CH32V00x family | [-] | [~] | [ ] | [-] | [ ] |
| CH32V103 | [~] | [~] | [~] | [-] | [~] |
| CH32V203 / CH32V205 / CH32V208 | [~] | [~] | [~] | [-] | [~] |
| CH32V303 / V305 / V307 | [~] | [~] | [~] | [-] | [~] |
| CH32V317 | [~] | [~] | [~] | [-] | [~] |
| CH32V4X7 / CH32H41X | [ ] | [~] | [~] | [ ] | [-] |
| CH32L103 | [ ] | [~] | [ ] | [-] | [ ] |
| CH32X0 / X3 | [ ] | [~] | [ ] | [-] | [ ] |
| CH32L102 | [ ] | [ ] | [ ] | [-] | [ ] |
| CH641 / CH643 / CH645 | [ ] | [?] | [?] | [ ] | [ ] |
| CH56x / CH57x / CH58x / CH59x | [ ] | [~] | [-] | [-] | [ ] |

### Puya (PY32)

| MCU family | USB | UART | I2C | I3C | CAN |
|---|---:|---:|---:|---:|---:|
| PY32F0xx (PY32F002A / F003 / F030) | [-] | [~] | [~] | [-] | [-] |
| PY32F072 | [~] | [~] | [~] | [-] | [~] |

### Raspberry Pi

| MCU family | USB | UART | I2C | I3C | CAN |
|---|---:|---:|---:|---:|---:|
| RP2040 | [~] | [~] | [~] | [ ] | [~] |
| RP2350 | [x] | [~] | [~] | [ ] | [ ] |

## Monorepo Layout

```
bareBoot/
├── Cargo.toml               # Virtual workspace manifest
├── crates/                  # Common platform-independent firmware libraries
│   ├── bareboot-protocol    # Katapult-compatible wire framing, CRC, and commands
│   ├── bareboot-core        # Core bootloader runtime traits, dispatcher, safe pins, paged flash writer
│   └── bareboot-engine      # Headless execution worker, makeflash runner, dual TOML parser
├── platforms/               # Concrete MCU bootloader platforms (all BootPlatform + BootRunner)
│   ├── stm32h503            # STM32H503 I2C/I3C/UART/USB (.cfg-driven)
│   ├── stm32g4              # STM32G431 FDCAN CAN/CAN-FD (.cfg-driven)
│   ├── py32f072             # PY32F072 UART / UART Multibus
│   ├── rp2350               # RP2350 USB CDC (+ bootrom IMAGE_DEFINITION in binary)
│   ├── rp2040               # RP2040 USB CDC / UART Multibus (boot2 at flash origin)
│   ├── ch32v203             # CH32V203 USB CDC / UART Multibus (RISC-V)
│   ├── ch32l103             # CH32L103 UART Multibus / single-wire (RISC-V, 6 variants)
│   └── nrf52840             # nRF52840 USB CDC (`usb`, default) / UARTE0 (`uart`)
├── host/                    # Host-side flashing tools and scripts
│   ├── bareboot-client      # Headless Katapult flashing client library
│   ├── bareboot-cli         # Command-line flashing tool
│   └── scripts/             # Flashing automation and helper scripts (Python, Bash)
├── configs/                 # Target board definition configuration profiles (*.toml)
├── artifacts/               # Precompiled bootloader binaries and ELF images
├── tests/                   # Hardware test apps, probes, and integration test crates
└── docs/                    # Technical and architecture documentation
```

## Build & Test

### Host Workspace (Core Crates + Host Tools)

```sh
# Build host tools and shared core libraries
cargo build --workspace

# Run all host unit tests
cargo test --workspace
```

### Host Flasher CLI

```sh
cargo run -p bareboot-cli -- --firmware path/to/firmware.bin --serial /dev/ttyACM0
# or --can can0 --node-id 0x100, --i2c /dev/i2c-1 --address 0x40, --memory
```

### Host TUI Cockpit

```sh
```

Tabs: Bus, Config, Build, Flash (wizard), Profiles. Keys: `1-5` tabs, `n/p` wizard steps, `m/e/i/c` backend, `r` run, `w` save config, `l/s/d` profiles, `q` quit.

### Unified Graphical Workbench (bareConfig in bareFOC)

The standalone `bareboot-gui` application has been absorbed into the unified `bareConfig` workbench in `bareFOC` (`bareFOC/bareConfig`) to provide a single, frictionless tool for bootloader configuration, target flashing, motor setup, and tuning.

- **Graphical Workbench**: Use `bareConfig` in the `bareFOC` repository for all graphical workflows across desktop, mobile, and web.
- **Headless Engine**: `crates/bareboot-engine` and `host/bareboot-client` serve as the public, headless service layer powering `bareConfig`.
- **Documentation**: See [barefoc.github.io/bareboot](https://barefoc.github.io/bareboot/) (Tools → GUI Workbench).

### Platform Firmware (Embedded)

Platform bootloaders reside in `platforms/` with isolated target toolchains;
each platform directory's `.cargo/config.toml` selects its triple and
`-Tlink.x`. Every platform implements the same `BootPlatform` contract
(`Flash` + `CommitFlash` regions, `Transport`, `Watchdog`, `Timer`,
`Arch`, plus `PinDriver` safe pins applied at platform init) and delegates
boot-window/CRC/journal/jump lifecycle to `bareboot_core::BootRunner`:

| Platform | Triple | Transport (default) | Arch | Boot slot | Commit journal | Measured image |
|---|---|---|---|---|---|---|
| `stm32h503` | `thumbv8m.main-none-eabihf` | I2C/I3C/UART(+USB cfg) | Cortex-M | 16 KiB | `0x08004000` sector | in `ci_check.sh` |
| `stm32g4` | `thumbv7em-none-eabihf` | FDCAN CAN / CAN-FD (`.cfg`) | Cortex-M | 16 KiB | `0x08004000` sector | in `ci_check.sh` |
| `py32f072` | `thumbv6m-none-eabi` | UART | Cortex-M | 16 KiB | `0x08004000` sector | in `ci_check.sh` |
| `rp2350` | `thumbv8m.main-none-eabihf` | USB CDC (embassy-usb bridge) | Cortex-M | 28 KiB (`0x10007000` journal) | core monotonic journal | 21,792 B |
| `rp2040` | `thumbv6m-none-eabi` | USB CDC (feature: UART Multibus) | Cortex-M | 28 KiB + 256 B boot2 | core monotonic journal | 25,680 B (MB: 18,480 B) |
| `ch32v203` | `riscv32imc-unknown-none-elf` | USB CDC (feature: UART Multibus) | RISC-V (`bareboot-arch-riscv`) | 28 KiB (`0x08007000` journal, app `0x08008000`) | core monotonic journal | 25,582 B (MB: 16,056 B) |
| `ch32l103` | `riscv32imac-unknown-none-elf` | UART Multibus (default) / single-wire | RISC-V (`bareboot-arch-riscv`) | 16 KiB (`0x08004000` journal, app `0x08005000`) | core monotonic journal | 16,112 B (text 16,088 + data 24) 🔶 |
| `nrf52840` | `thumbv7em-none-eabihf` | USB CDC (`usb`, default) / UARTE0 (`uart`) | Cortex-M | 32 KiB (journal `0x00008000`, app `0x00009000`) | core monotonic journal | 21,048 B / 11,708 B 🔶 |

Verification is code-only for the RP/CH32 migrations and the nRF52840 platform
(🔶; cross-compile + host tests; no hardware in those changes) —
STM32H503 is hardware-verified.

```sh
# RP2350 USB CDC bootloader
cd platforms/rp2350
cargo build --release
cargo test --target x86_64-unknown-linux-gnu   # host boot-helper tests

# CH32V203 USB bootloader (requires the ref/ch32-hal checkout)
cd platforms/ch32v203
cargo build --release
```

> **Commit-journal migration (RP2/CH32):** the core `MonotonicCommitJournal`
> format is authoritative. RP targets previously used a local
> `commit_state` codec and CH32 none at all; apps flashed by those
> bootloaders decode as invalid and land in recovery for **one reflash**
> through the new bootloader (never boots torn).

## Configuration

Target board definitions are stored under `configs/`:

```toml
# configs/bareboot.toml
target = "ch32v203"
transport = "can"   # can | i2c | uart | usb
boot_window_ms = 300
```

Flash profiles are stored under `./profiles/*.toml`.

## Documentation

- [BareBoot documentation](https://barefoc.github.io/bareboot/): handsfree entry, protocols, targets, and tools.

## License

MIT OR Apache-2.0

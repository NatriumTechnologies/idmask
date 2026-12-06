# idmask

A zero-dependency, reversible, system-wide hardware & system identifier masking CLI + interactive terminal UI (TUI) for Debian-based Linux distributions (Debian, Kali, Ubuntu), written in **Rust**.

## Features
- **Interactive Terminal UI (`sudo idmask` / `sudo idmask ui`)** — full-screen box-drawn TUI with live state badges (`MASKED` / `STAGED` / `REAL`), side-by-side saved factory defaults, inline modal editor with validation, and single-key actions.
- **Factory Default HWID Saver & Verified Restore** — automatically captures your true unmasked hardware IDs to `/etc/idmask/defaults.conf` before first mask (refuses to overwrite defaults while masked), and verifies every restored ID against the saved snapshot on `restore`.
- **Zero external crate dependencies** — compiles to a single ~500 KB native binary using Linux syscalls (`mount(2)`, `umount2(2)`, `sethostname(2)`, `termios`) and `/dev/urandom`.
- **Non-destructive & fully reversible** — uses read-only `MS_BIND` mounts over canonical sysfs/system paths instead of modifying firmware or loading risky kernel modules.

### Supported Identifiers
- **DMI / SMBIOS (`/sys/class/dmi/id/*`)**: `product_uuid`, `product_serial`, `product_name`, `product_version`, `product_sku`, `product_family`, `board_serial`, `board_name`, `board_vendor`, `chassis_serial`, `chassis_vendor`, `sys_vendor`, `bios_vendor`, `bios_version`, `bios_date` (preserves original `0400`/`0444` file permissions).
- **Machine ID (`/etc/machine-id` & `/var/lib/dbus/machine-id`)**: read-only bind-mount; the real file on disk is untouched.
- **Transient Hostname**: updated via `sethostname(2)` with original saved in `/etc/idmask/defaults.conf` and `/run/idmask/orig-hostname`.
- **Network MAC Addresses**: manages `/etc/NetworkManager/conf.d/99-idmask-mac.conf` for Wi-Fi and Ethernet (`random`, `stable`, or a custom locally-administered unicast MAC).
- **Boot Persistence**: optional `idmask.service` systemd unit (`sudo idmask enable`) running before `NetworkManager` and `display-manager`.

## Build & Install (Debian / Kali / Ubuntu)

Requires Rust (`rustc` >= 1.85 / edition 2024):

```bash
git clone https://github.com/NatriumTechnologies/idmask.git
cd idmask
cargo test
cargo build --release
sudo install -m 0755 target/release/idmask /usr/local/bin/idmask
```

## Interactive Terminal UI

Run `sudo idmask` (or `sudo idmask ui` / `sudo idmask tui`):

| Key | Action |
|---|---|
| `↑` / `↓` or `j` / `k` | Navigate identifiers |
| `Enter` / `e` | Edit selected ID value in modal (empty = unmask) |
| `r` | Randomize selected ID |
| `R` | Randomize ALL IDs |
| `u` / `Delete` | Unset (revert) selected ID to real hardware value |
| `a` | Apply all masks to live system (auto-saves defaults first) |
| `x` | Restore all real hardware IDs & verify against saved defaults |
| `s` | Save factory default hardware snapshot (`/etc/idmask/defaults.conf`) |
| `b` | Toggle boot persistence (`idmask.service`) |
| `q` / `Esc` | Quit |

*(Running `idmask` without `sudo` opens the TUI in safe read-only preview mode.)*

## CLI Usage

```bash
# Save factory default hardware snapshot manually (also auto-saved on first init/apply)
sudo idmask backup

# Compare saved factory defaults against current live values
sudo idmask defaults

# View current visible IDs and mask state
idmask status

# Generate a randomized profile in /etc/idmask/config.conf and apply it
sudo idmask init --apply

# Customize a specific identifier
sudo idmask set product_uuid 11111111-2222-4333-8444-555555555555 --apply
sudo idmask set board_serial MB-CUSTOM9921 --apply
sudo idmask set mac random --apply

# Revert a single identifier back to its real value
sudo idmask unset hostname --apply

# Re-randomize specific categories (all|dmi|uuid|serials|machine-id|hostname|mac)
sudo idmask randomize serials --apply
sudo idmask randomize all --apply

# Persist across reboots via systemd
sudo idmask enable

# Completely restore real hardware IDs and verify against /etc/idmask/defaults.conf
sudo idmask restore
```

## Limitations
`idmask` operates cleanly in Linux userspace/VFS without kernel modules. Low-level hardware identifiers read directly via proprietary drivers or privileged ioctls (such as NVIDIA GPU UUIDs, CPUID, PCI/USB device IDs, and NVMe firmware serials) are not altered on bare metal; for full hardware virtualization, use QEMU/KVM (`virt-manager`).

## License
MIT

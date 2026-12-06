# idmask

A zero-dependency, reversible, system-wide hardware & system identifier masking CLI for Debian-based Linux distributions (Debian, Kali, Ubuntu), written in **Rust**.

## Features
- **Zero external crate dependencies** — compiles to a single ~457 KB native binary using Linux syscalls (`mount(2)`, `umount2(2)`, `sethostname(2)`) and `/dev/urandom`.
- **Non-destructive & fully reversible** — uses read-only `MS_BIND` mounts over canonical sysfs/system paths instead of modifying firmware or loading risky kernel modules.
- **Selective per-ID control** — mask, customize, randomize, or unmask individual identifiers anytime without breaking desktop drivers (KDE, NVIDIA, DisplayLink).

### Supported Identifiers
- **DMI / SMBIOS (`/sys/class/dmi/id/*`)**: `product_uuid`, `product_serial`, `product_name`, `product_version`, `product_sku`, `product_family`, `board_serial`, `board_name`, `board_vendor`, `chassis_serial`, `chassis_vendor`, `sys_vendor`, `bios_vendor`, `bios_version`, `bios_date` (preserves original `0400`/`0444` file permissions).
- **Machine ID (`/etc/machine-id` & `/var/lib/dbus/machine-id`)**: read-only bind-mount; the real file on disk is untouched.
- **Transient Hostname**: updated via `sethostname(2)` with original saved in `/run/idmask/orig-hostname` for exact restore.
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

## Usage

```bash
# View current visible IDs and mask state (REAL vs MASKED)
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

# Disable boot persistence
sudo idmask disable

# Completely restore all real hardware IDs and remove all bind-mounts
sudo idmask restore
```

## Limitations
`idmask` operates cleanly in Linux userspace/VFS without kernel modules. Low-level hardware identifiers read directly via proprietary drivers or privileged ioctls (such as NVIDIA GPU UUIDs, CPUID, PCI/USB device IDs, and NVMe firmware serials) are not altered on bare metal; for full hardware virtualization, use QEMU/KVM (`virt-manager`).

## License
MIT

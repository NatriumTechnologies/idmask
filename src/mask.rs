//! Core apply / restore / status / defaults verification / systemd engine for idmask.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{ALL_KEYS, CONFIG_PATH, Config, DMI_FIELDS};
use crate::snapshot::{DEFAULTS_PATH, DefaultsSnapshot, ensure_saved, is_virtual_nic};
use crate::sys::{
    active_mount_targets, bind_mount_readonly, canonical_target, current_hostname,
    set_live_hostname, unmount_all,
};

pub const RUNTIME_DIR: &str = "/run/idmask";
pub const NM_DROPIN_PATH: &str = "/etc/NetworkManager/conf.d/99-idmask-mac.conf";
pub const SYSTEMD_UNIT_PATH: &str = "/etc/systemd/system/idmask.service";
const DMI_ROOT: &str = "/sys/class/dmi/id";
const MACHINE_ID_PATH: &str = "/etc/machine-id";

#[derive(Debug)]
pub struct ApplyReport {
    pub defaults_auto_saved: bool,
    pub dmi_masked: usize,
    pub dmi_skipped: usize,
    pub machine_id_masked: bool,
    pub hostname_masked: bool,
    pub nm_mac_written: bool,
}

#[derive(Debug)]
pub struct RestoreReport {
    pub unmounted: usize,
    pub hostname_restored: Option<String>,
    pub nm_mac_removed: bool,
    pub verified_matches: usize,
    pub verified_mismatches: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Masked,
    Staged,
    Real,
}

#[derive(Debug, Clone)]
pub struct IdRow {
    pub key: &'static str,
    pub state: RowState,
    pub live_value: String,
    pub configured_value: Option<String>,
    pub default_value: Option<String>,
}

/// Apply every configured identifier mask cleanly and idempotently.
/// Automatically saves the real default hardware snapshot to `/etc/idmask/defaults.conf`
/// if one does not exist yet (and no masks are currently active).
pub fn apply(cfg: &Config) -> io::Result<ApplyReport> {
    let defaults_auto_saved = ensure_saved().unwrap_or(false);

    let runtime = Path::new(RUNTIME_DIR);
    let dmi_stage = runtime.join("dmi");
    fs::create_dir_all(&dmi_stage)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(runtime, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(&dmi_stage, fs::Permissions::from_mode(0o755));
    }

    let mut report = ApplyReport {
        defaults_auto_saved,
        dmi_masked: 0,
        dmi_skipped: 0,
        machine_id_masked: false,
        hostname_masked: false,
        nm_mac_written: false,
    };

    // 1. DMI / SMBIOS bind-mounts
    for &field in DMI_FIELDS {
        let target = Path::new(DMI_ROOT).join(field);
        if let Some(value) = cfg.dmi.get(field) {
            if !target.exists() {
                report.dmi_skipped += 1;
                continue;
            }
            let staged = dmi_stage.join(field);
            unmount_all(&target)?;
            fs::write(&staged, format!("{value}\n"))?;
            bind_mount_readonly(&staged, &target)?;
            report.dmi_masked += 1;
        } else if target.exists() {
            unmount_all(&target)?;
        }
    }

    // 2. /etc/machine-id non-destructive read-only bind-mount
    let mid_target = Path::new(MACHINE_ID_PATH);
    if let Some(mid) = cfg.machine_id.as_deref() {
        let staged = runtime.join("machine-id");
        unmount_all(mid_target)?;
        fs::write(&staged, format!("{mid}\n"))?;
        bind_mount_readonly(&staged, mid_target)?;
        report.machine_id_masked = true;
    } else {
        unmount_all(mid_target)?;
    }

    // 3. Transient hostname (original saved once in /run/idmask/orig-hostname)
    let orig_host_file = runtime.join("orig-hostname");
    if let Some(new_host) = cfg.hostname.as_deref() {
        if !orig_host_file.exists() {
            let fallback = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH))
                .ok()
                .and_then(|s| s.hostname)
                .or_else(|| current_hostname().ok());
            if let Some(cur) = fallback {
                let _ = fs::write(&orig_host_file, format!("{cur}\n"));
            }
        }
        set_live_hostname(new_host)?;
        report.hostname_masked = true;
    } else if let Ok(saved) = fs::read_to_string(&orig_host_file) {
        let orig = saved.trim();
        if !orig.is_empty() {
            let _ = set_live_hostname(orig);
        }
        let _ = fs::remove_file(&orig_host_file);
    }

    // 4. NetworkManager MAC address masking drop-in
    if cfg.mac_wifi.is_some() || cfg.mac_ethernet.is_some() {
        write_nm_mac_dropin(cfg.mac_wifi.as_deref(), cfg.mac_ethernet.as_deref())?;
        report.nm_mac_written = true;
    } else if Path::new(NM_DROPIN_PATH).exists() {
        let _ = fs::remove_file(NM_DROPIN_PATH);
        reload_network_manager();
    }

    Ok(report)
}

/// Completely undo all active idmask bind-mounts, MAC drop-in, and hostname changes,
/// restoring the machine back to its saved default hardware identifiers and verifying them.
pub fn restore() -> io::Result<RestoreReport> {
    let mut report = RestoreReport {
        unmounted: 0,
        hostname_restored: None,
        nm_mac_removed: false,
        verified_matches: 0,
        verified_mismatches: 0,
    };

    for &field in DMI_FIELDS {
        let target = Path::new(DMI_ROOT).join(field);
        if target.exists() {
            report.unmounted += unmount_all(&target)?;
        }
    }

    let mid_target = Path::new(MACHINE_ID_PATH);
    if mid_target.exists() {
        report.unmounted += unmount_all(mid_target)?;
    }

    // Restore hostname from /run/idmask/orig-hostname, falling back to /etc/idmask/defaults.conf or /etc/hostname
    let orig_host_file = Path::new(RUNTIME_DIR).join("orig-hostname");
    let target_host = fs::read_to_string(&orig_host_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            DefaultsSnapshot::load(Path::new(DEFAULTS_PATH))
                .ok()
                .and_then(|s| s.hostname)
        })
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    if let Some(orig) = target_host {
        if current_hostname().ok().as_deref() != Some(orig.as_str()) {
            set_live_hostname(&orig)?;
            report.hostname_restored = Some(orig);
        }
    }

    if Path::new(NM_DROPIN_PATH).exists() {
        fs::remove_file(NM_DROPIN_PATH)?;
        reload_network_manager();
        report.nm_mac_removed = true;
    }

    let _ = fs::remove_dir_all(RUNTIME_DIR);

    // Verify restored live values against saved factory defaults if present
    if let Ok(snap) = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH)) {
        if let Some(ref expected) = snap.machine_id {
            if read_trimmed(Path::new(MACHINE_ID_PATH)) == *expected {
                report.verified_matches += 1;
            } else {
                report.verified_mismatches += 1;
            }
        }
        if let Some(ref expected) = snap.hostname {
            if current_hostname().ok().as_deref() == Some(expected.as_str()) {
                report.verified_matches += 1;
            } else {
                report.verified_mismatches += 1;
            }
        }
        for (field, expected) in &snap.dmi {
            let p = Path::new(DMI_ROOT).join(field);
            if p.exists() {
                if read_trimmed(&p) == *expected {
                    report.verified_matches += 1;
                } else {
                    report.verified_mismatches += 1;
                }
            }
        }
    }

    Ok(report)
}

/// Collect unified live, configured, and saved-default rows for both CLI and TUI views.
pub fn collect_rows(cfg: &Config, defaults: Option<&DefaultsSnapshot>) -> Vec<IdRow> {
    let active = active_mount_targets().unwrap_or_default();
    let nm_active = read_nm_policies();
    let mut rows = Vec::with_capacity(ALL_KEYS.len());

    for &key in ALL_KEYS {
        let configured = cfg.get_field(key).map(String::from);
        let default_value = defaults.and_then(|d| d.get_key(key)).map(String::from);

        let (is_masked, live_value) = match key {
            "machine_id" => {
                let m = active.contains(&canonical_target(Path::new(MACHINE_ID_PATH)));
                (m, read_trimmed(Path::new(MACHINE_ID_PATH)))
            }
            "hostname" => {
                let cur = current_hostname().unwrap_or_else(|_| "<error>".into());
                let m = Path::new(RUNTIME_DIR).join("orig-hostname").exists()
                    || default_value.as_deref().is_some_and(|d| d != cur);
                (m, cur)
            }
            "mac_wifi" => {
                let live_pol = nm_active.0.clone();
                let m = live_pol.is_some();
                let live = live_pol.unwrap_or_else(|| {
                    first_nic_mac(true).unwrap_or_else(|| "<no wifi nic>".into())
                });
                (m, live)
            }
            "mac_ethernet" => {
                let live_pol = nm_active.1.clone();
                let m = live_pol.is_some();
                let live = live_pol.unwrap_or_else(|| {
                    first_nic_mac(false).unwrap_or_else(|| "<no eth nic>".into())
                });
                (m, live)
            }
            dmi_key => {
                let p = Path::new(DMI_ROOT).join(dmi_key);
                if !p.exists() {
                    continue;
                }
                let m = active.contains(&canonical_target(&p));
                (m, read_trimmed(&p))
            }
        };

        let state = if is_masked {
            if configured.as_deref().is_some_and(|c| c != live_value) {
                RowState::Staged
            } else {
                RowState::Masked
            }
        } else if configured.is_some() {
            RowState::Staged
        } else {
            RowState::Real
        };

        rows.push(IdRow {
            key,
            state,
            live_value,
            configured_value: configured,
            default_value,
        });
    }
    rows
}

fn read_nm_policies() -> (Option<String>, Option<String>) {
    let Ok(text) = fs::read_to_string(NM_DROPIN_PATH) else {
        return (None, None);
    };
    let mut wifi = None;
    let mut eth = None;
    for line in text.lines() {
        let l = line.trim();
        if let Some(v) = l.strip_prefix("wifi.cloned-mac-address=") {
            wifi = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("ethernet.cloned-mac-address=") {
            eth = Some(v.trim().to_string());
        }
    }
    (wifi, eth)
}

fn first_nic_mac(wifi: bool) -> Option<String> {
    let entries = fs::read_dir("/sys/class/net").ok()?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if is_virtual_nic(name) {
            continue;
        }
        let is_wl = name.starts_with("wl");
        if wifi == is_wl {
            let mac = read_trimmed(&p.join("address"));
            let state = read_trimmed(&p.join("operstate"));
            return Some(format!("{mac} ({name}, {state})"));
        }
    }
    None
}

fn write_nm_mac_dropin(wifi: Option<&str>, eth: Option<&str>) -> io::Result<()> {
    let path = Path::new(NM_DROPIN_PATH);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut content = String::new();
    content.push_str("# Managed by idmask — remove via `sudo idmask restore`\n");
    if wifi.is_some() {
        content.push_str("[device]\nwifi.scan-rand-mac-address=yes\n\n");
    }
    content.push_str("[connection]\n");
    if let Some(w) = wifi {
        content.push_str(&format!("wifi.cloned-mac-address={w}\n"));
    }
    if let Some(e) = eth {
        content.push_str(&format!("ethernet.cloned-mac-address={e}\n"));
    }
    fs::write(path, content)?;
    reload_network_manager();
    Ok(())
}

fn reload_network_manager() {
    let _ = Command::new("nmcli")
        .args(["general", "reload", "conf"])
        .status();
}

/// Install and enable the boot-time systemd unit so masks apply automatically at boot.
pub fn enable_boot_service(binary_path: &Path) -> io::Result<()> {
    let unit = format!(
        "[Unit]\n\
Description=idmask system-wide hardware and system identifier masking\n\
DefaultDependencies=no\n\
After=local-fs.target systemd-udev-settle.service\n\
Before=NetworkManager.service display-manager.service multi-user.target\n\
ConditionPathExists={CONFIG_PATH}\n\
\n\
[Service]\n\
Type=oneshot\n\
RemainAfterExit=yes\n\
ExecStart={} apply\n\
ExecStop={} restore\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n",
        binary_path.display(),
        binary_path.display()
    );
    fs::write(SYSTEMD_UNIT_PATH, unit)?;
    run_systemctl(&["daemon-reload"])?;
    run_systemctl(&["enable", "idmask.service"])?;
    Ok(())
}

pub fn disable_boot_service() -> io::Result<()> {
    let _ = run_systemctl(&["disable", "idmask.service"]);
    if Path::new(SYSTEMD_UNIT_PATH).exists() {
        fs::remove_file(SYSTEMD_UNIT_PATH)?;
    }
    let _ = run_systemctl(&["daemon-reload"]);
    Ok(())
}

pub fn is_boot_enabled() -> bool {
    Command::new("systemctl")
        .args(["is-enabled", "--quiet", "idmask.service"])
        .status()
        .is_ok_and(|s| s.success())
}

fn run_systemctl(args: &[&str]) -> io::Result<()> {
    let status = Command::new("systemctl").args(args).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "systemctl {} failed ({status})",
            args.join(" ")
        )));
    }
    Ok(())
}

/// Print structured status table of every identifier, state, live value, and saved default.
pub fn print_status() -> io::Result<()> {
    let cfg = Config::load(Path::new(CONFIG_PATH)).unwrap_or_default();
    let defaults = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH)).ok();
    let cfg_exists = Path::new(CONFIG_PATH).exists();
    let boot_enabled = is_boot_enabled();

    println!("\x1b[1midmask status\x1b[0m");
    println!(
        "  Config   : {} ({})",
        CONFIG_PATH,
        if cfg_exists { "present" } else { "not initialized — run `sudo idmask init`" }
    );
    println!(
        "  Defaults : {} ({})",
        DEFAULTS_PATH,
        if defaults.is_some() { "\x1b[32msaved\x1b[0m" } else { "\x1b[33mnot saved — run `sudo idmask backup`\x1b[0m" }
    );
    println!(
        "  Boot     : {}",
        if boot_enabled {
            "\x1b[32menabled\x1b[0m (idmask.service)"
        } else {
            "\x1b[33mdisabled\x1b[0m"
        }
    );
    println!();
    println!("  {:<18} {:<10} {}", "IDENTIFIER", "STATE", "VISIBLE VALUE");
    println!("  {}", "-".repeat(74));

    for row in collect_rows(&cfg, defaults.as_ref()) {
        let badge = match row.state {
            RowState::Masked => "\x1b[32mMASKED\x1b[0m    ",
            RowState::Staged => "\x1b[33mSTAGED\x1b[0m    ",
            RowState::Real => "\x1b[90mREAL\x1b[0m      ",
        };
        println!("  {:<18} {} {}", row.key, badge, row.live_value);
    }

    println!();
    if let Ok(entries) = fs::read_dir("/sys/class/net") {
        let mut ifaces: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        ifaces.sort();
        for p in ifaces {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_virtual_nic(name) {
                continue;
            }
            let addr = read_trimmed(&p.join("address"));
            let state = read_trimmed(&p.join("operstate"));
            println!("  {:<18} {:<10} {} ({})", format!("nic:{name}"), "LIVE", addr, state);
        }
    }
    Ok(())
}

/// Print the saved factory/default hardware snapshot vs current live values.
pub fn print_defaults() -> Result<(), String> {
    let snap = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH)).map_err(|e| {
        format!("cannot load {DEFAULTS_PATH}: {e} (run `sudo idmask backup` first)")
    })?;
    println!("\x1b[1midmask saved factory defaults\x1b[0m ({DEFAULTS_PATH}, epoch={})", snap.saved_epoch);
    println!();
    println!("  {:<18} {:<10} {:<38} {}", "IDENTIFIER", "MATCH", "SAVED DEFAULT", "LIVE NOW");
    println!("  {}", "-".repeat(96));

    let show = |label: &str, saved: &str, live: &str| {
        let badge = if saved == live {
            "\x1b[32mMATCH\x1b[0m     "
        } else {
            "\x1b[33mDIFF\x1b[0m      "
        };
        println!("  {:<18} {} {:<38} {}", label, badge, saved, live);
    };

    if let Some(ref mid) = snap.machine_id {
        show("machine_id", mid, &read_trimmed(Path::new(MACHINE_ID_PATH)));
    }
    if let Some(ref host) = snap.hostname {
        show("hostname", host, &current_hostname().unwrap_or_default());
    }
    for (nic, mac) in &snap.nics {
        let live = read_trimmed(&Path::new("/sys/class/net").join(nic).join("address"));
        show(&format!("nic:{nic}"), mac, &live);
    }
    for (field, val) in &snap.dmi {
        let live = read_trimmed(&Path::new(DMI_ROOT).join(field));
        show(field, val, &live);
    }
    Ok(())
}

pub fn read_trimmed(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(s) => s.trim().to_string(),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => "<root-only>".into(),
        Err(_) => "<unavailable>".into(),
    }
}

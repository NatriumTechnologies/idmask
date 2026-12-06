//! Core apply / restore / status / systemd management engine for idmask.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{CONFIG_PATH, Config, DMI_FIELDS};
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
}

/// Apply every configured identifier mask cleanly and idempotently.
pub fn apply(cfg: &Config) -> io::Result<ApplyReport> {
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
            // Unmount any existing bind-mount(s) first before replacing staged file
            unmount_all(&target)?;
            fs::write(&staged, format!("{value}\n"))?;
            bind_mount_readonly(&staged, &target)?;
            report.dmi_masked += 1;
        } else if target.exists() {
            // Field was unset in config; unmount any prior mask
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
            if let Ok(cur) = current_hostname() {
                let _ = fs::write(&orig_host_file, format!("{cur}\n"));
            }
        }
        set_live_hostname(new_host)?;
        report.hostname_masked = true;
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

/// Completely undo all active idmask bind-mounts, MAC drop-in, and hostname changes.
pub fn restore() -> io::Result<RestoreReport> {
    let mut report = RestoreReport {
        unmounted: 0,
        hostname_restored: None,
        nm_mac_removed: false,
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

    let orig_host_file = Path::new(RUNTIME_DIR).join("orig-hostname");
    if let Ok(saved) = fs::read_to_string(&orig_host_file) {
        let orig = saved.trim().to_string();
        if !orig.is_empty() {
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
    Ok(report)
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

/// Print a structured status table of every identifier, whether it is currently masked,
/// and active network interface MAC addresses.
pub fn print_status() -> io::Result<()> {
    let active = active_mount_targets().unwrap_or_default();
    let cfg_exists = Path::new(CONFIG_PATH).exists();
    let boot_enabled = is_boot_enabled();

    println!("\x1b[1midmask status\x1b[0m");
    println!(
        "  Config : {} ({})",
        CONFIG_PATH,
        if cfg_exists { "present" } else { "not initialized — run `sudo idmask init`" }
    );
    println!(
        "  Boot   : {}",
        if boot_enabled {
            "\x1b[32menabled\x1b[0m (idmask.service)"
        } else {
            "\x1b[33mdisabled\x1b[0m"
        }
    );
    println!();
    println!("  {:<20} {:<10} {}", "IDENTIFIER", "STATE", "VISIBLE VALUE");
    println!("  {}", "-".repeat(74));

    // machine-id
    let mid_masked = active.contains(&canonical_target(Path::new(MACHINE_ID_PATH)));
    let mid_val = read_trimmed(Path::new(MACHINE_ID_PATH));
    print_row("machine_id", mid_masked, &mid_val);

    // hostname
    let host_masked = Path::new(RUNTIME_DIR).join("orig-hostname").exists();
    let host_val = current_hostname().unwrap_or_else(|_| "<error>".into());
    print_row("hostname", host_masked, &host_val);

    // NetworkManager MAC drop-in
    let nm_masked = Path::new(NM_DROPIN_PATH).exists();
    let nm_val = if nm_masked {
        summarize_nm_dropin()
    } else {
        "real hardware MACs".into()
    };
    print_row("nm_mac_policy", nm_masked, &nm_val);

    // Live NIC MACs
    if let Ok(entries) = fs::read_dir("/sys/class/net") {
        let mut ifaces: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        ifaces.sort();
        for p in ifaces {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "lo" || name.starts_with("tun") || name.starts_with("wg") || name.starts_with("docker") {
                continue;
            }
            let addr = read_trimmed(&p.join("address"));
            let state = read_trimmed(&p.join("operstate"));
            println!("  {:<20} {:<10} {} ({})", format!("nic:{name}"), "LIVE", addr, state);
        }
    }

    println!();
    for &field in DMI_FIELDS {
        let p = Path::new(DMI_ROOT).join(field);
        if !p.exists() {
            continue;
        }
        let masked = active.contains(&canonical_target(&p));
        let val = read_trimmed(&p);
        print_row(field, masked, &val);
    }
    Ok(())
}

fn print_row(name: &str, masked: bool, value: &str) {
    let badge = if masked {
        "\x1b[32mMASKED\x1b[0m    "
    } else {
        "\x1b[90mREAL\x1b[0m      "
    };
    println!("  {:<20} {} {}", name, badge, value);
}

fn read_trimmed(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(s) => s.trim().to_string(),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => "<root-only>".into(),
        Err(_) => "<unavailable>".into(),
    }
}

fn summarize_nm_dropin() -> String {
    let Ok(text) = fs::read_to_string(NM_DROPIN_PATH) else {
        return "configured".into();
    };
    let parts: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("cloned-mac-address="))
        .collect();
    if parts.is_empty() {
        "configured".into()
    } else {
        parts.join(", ")
    }
}

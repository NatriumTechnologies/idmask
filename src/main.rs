//! idmask — reversible, system-wide hardware & system identifier masking CLI + TUI for Debian/Kali Linux.

mod config;
mod mask;
mod snapshot;
mod sys;
mod tui;

use std::env;
use std::path::Path;
use std::process;

use crate::config::{CONFIG_PATH, Config};
use crate::snapshot::{DEFAULTS_PATH, DefaultsSnapshot};

const USAGE: &str = "\
idmask v0.3.0 — reversible system-wide hardware & system ID masking for Debian/Kali Linux

USAGE:
  idmask                                 Open interactive terminal UI (when in a TTY)
  idmask ui | tui                        Open interactive terminal UI
  idmask status                          Show current visible IDs & mask state
  idmask backup [--force]                Save real factory hardware IDs to /etc/idmask/defaults.conf
  idmask defaults                        Show saved factory defaults vs current live values
  idmask init [--apply]                  Generate /etc/idmask/config.conf with random IDs
  idmask apply                           Apply all configured masks (auto-saves defaults first)
  idmask restore                         Unmask everything, restore saved defaults & verify match
  idmask randomize [TARGET] [--apply]    Regenerate IDs (all|dmi|uuid|serials|machine-id|hostname|mac)
  idmask set <KEY> <VALUE> [--apply]     Set a specific ID in config (e.g. product_uuid, board_serial, mac)
  idmask unset <KEY> [--apply]           Remove a specific ID from config (restore real value)
  idmask enable                          Enable boot-time idmask.service
  idmask disable                         Disable boot-time idmask.service
  idmask help                            Show this help

KEYS:
  machine_id, hostname, mac, mac_wifi, mac_ethernet,
  product_uuid, product_serial, product_name, product_version, product_sku,
  product_family, board_serial, board_name, board_vendor, chassis_serial,
  chassis_vendor, sys_vendor, bios_vendor, bios_version, bios_date
";

fn require_root(cmd: &str) {
    if !sys::is_root() {
        eprintln!("idmask {cmd}: root privileges required (run with `sudo idmask {cmd}`)");
        process::exit(1);
    }
}

fn main() {
    sys::reset_sigpipe();
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        if sys::is_interactive_tty() {
            if let Err(err) = tui::run() {
                eprintln!("idmask: error: {err}");
                process::exit(1);
            }
        } else {
            print!("{USAGE}");
        }
        return;
    };

    let res = match cmd {
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        "ui" | "tui" => tui::run(),
        "status" => mask::print_status().map_err(|e| e.to_string()),
        "backup" | "save-defaults" => cmd_backup(&args[1..]),
        "defaults" | "show-defaults" => mask::print_defaults(),
        "init" => cmd_init(&args[1..]),
        "apply" => cmd_apply(),
        "restore" => cmd_restore(),
        "randomize" => cmd_randomize(&args[1..]),
        "set" => cmd_set(&args[1..]),
        "unset" => cmd_unset(&args[1..]),
        "enable" => cmd_enable(),
        "disable" => cmd_disable(),
        other => Err(format!("unknown command '{other}' (try `idmask help`)")),
    };

    if let Err(err) = res {
        eprintln!("idmask: error: {err}");
        process::exit(1);
    }
}

fn cmd_backup(args: &[String]) -> Result<(), String> {
    require_root("backup");
    let force = args.iter().any(|a| a == "--force" || a == "-f");
    let path = Path::new(DEFAULTS_PATH);
    if path.exists() && !force {
        return Err(format!(
            "{DEFAULTS_PATH} already exists (use `sudo idmask backup --force` after `restore` to overwrite)"
        ));
    }
    let snap = DefaultsSnapshot::capture_real()?;
    snap.save(path).map_err(|e| e.to_string())?;
    println!(
        "Saved factory default hardware snapshot to {DEFAULTS_PATH} ({} DMI fields, {} NICs, machine_id={}, hostname={})",
        snap.dmi.len(),
        snap.nics.len(),
        snap.machine_id.as_deref().unwrap_or("<none>"),
        snap.hostname.as_deref().unwrap_or("<none>")
    );
    Ok(())
}

fn cmd_init(args: &[String]) -> Result<(), String> {
    require_root("init");
    let apply_now = args.iter().any(|a| a == "--apply");
    if let Ok(true) = snapshot::ensure_saved() {
        println!("Auto-saved real factory defaults snapshot to {DEFAULTS_PATH}");
    }
    let cfg = Config::generate_random().map_err(|e| e.to_string())?;
    cfg.save(Path::new(CONFIG_PATH)).map_err(|e| e.to_string())?;
    println!("Wrote fresh randomized profile to {CONFIG_PATH}");
    if apply_now {
        run_apply(&cfg)?;
    } else {
        println!("Run `sudo idmask apply` (or `sudo idmask ui`) to activate or customize.");
    }
    Ok(())
}

fn cmd_apply() -> Result<(), String> {
    require_root("apply");
    let cfg = Config::load(Path::new(CONFIG_PATH)).map_err(|e| {
        format!("cannot load {CONFIG_PATH}: {e} (run `sudo idmask init` first)")
    })?;
    run_apply(&cfg)
}

fn run_apply(cfg: &Config) -> Result<(), String> {
    let rep = mask::apply(cfg).map_err(|e| e.to_string())?;
    if rep.defaults_auto_saved {
        println!("Auto-saved real factory defaults snapshot to {DEFAULTS_PATH}");
    }
    println!(
        "Applied idmask: {} DMI field(s) masked ({} skipped), machine_id={}, hostname={}, nm_mac={}",
        rep.dmi_masked,
        rep.dmi_skipped,
        if rep.machine_id_masked { "masked" } else { "real" },
        if rep.hostname_masked { "masked" } else { "real" },
        if rep.nm_mac_written { "configured" } else { "real" }
    );
    if rep.nm_mac_written {
        println!("Note: reconnect Wi-Fi/Ethernet (or reboot) for NetworkManager to apply the new MAC.");
    }
    Ok(())
}

fn cmd_restore() -> Result<(), String> {
    require_root("restore");
    let rep = mask::restore().map_err(|e| e.to_string())?;
    println!(
        "Restored real IDs: {} bind-mount(s) removed, hostname={}, nm_mac_removed={}",
        rep.unmounted,
        rep.hostname_restored.as_deref().unwrap_or("unchanged"),
        rep.nm_mac_removed
    );
    if rep.verified_matches + rep.verified_mismatches > 0 {
        println!(
            "Default snapshot verification: {} matched, {} mismatched ({DEFAULTS_PATH})",
            rep.verified_matches, rep.verified_mismatches
        );
    }
    Ok(())
}

fn cmd_randomize(args: &[String]) -> Result<(), String> {
    require_root("randomize");
    let apply_now = args.iter().any(|a| a == "--apply");
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("all");

    let path = Path::new(CONFIG_PATH);
    let mut cfg = if path.exists() {
        Config::load(path).map_err(|e| e.to_string())?
    } else {
        Config::default()
    };
    cfg.randomize_target(target)?;
    cfg.save(path).map_err(|e| e.to_string())?;
    println!("Randomized '{target}' in {CONFIG_PATH}");
    if apply_now {
        run_apply(&cfg)?;
    }
    Ok(())
}

fn cmd_set(args: &[String]) -> Result<(), String> {
    require_root("set");
    let apply_now = args.iter().any(|a| a == "--apply");
    let pos: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    if pos.len() < 2 {
        return Err("usage: sudo idmask set <KEY> <VALUE> [--apply]".into());
    }
    let key = pos[0];
    let val = pos[1..].join(" ");

    let path = Path::new(CONFIG_PATH);
    let mut cfg = if path.exists() {
        Config::load(path).map_err(|e| e.to_string())?
    } else {
        Config::default()
    };
    cfg.set_field(key, &val)?;
    cfg.save(path).map_err(|e| e.to_string())?;
    println!("Set {key} = {val}");
    if apply_now {
        run_apply(&cfg)?;
    }
    Ok(())
}

fn cmd_unset(args: &[String]) -> Result<(), String> {
    require_root("unset");
    let apply_now = args.iter().any(|a| a == "--apply");
    let Some(key) = args.iter().find(|a| !a.starts_with('-')).map(String::as_str) else {
        return Err("usage: sudo idmask unset <KEY> [--apply]".into());
    };
    let path = Path::new(CONFIG_PATH);
    let mut cfg = Config::load(path).map_err(|e| e.to_string())?;
    cfg.unset_field(key)?;
    cfg.save(path).map_err(|e| e.to_string())?;
    println!("Unset {key} (will use real hardware ID)");
    if apply_now {
        run_apply(&cfg)?;
    }
    Ok(())
}

fn cmd_enable() -> Result<(), String> {
    require_root("enable");
    let bin = env::current_exe().map_err(|e| e.to_string())?;
    mask::enable_boot_service(&bin).map_err(|e| e.to_string())?;
    println!("Enabled boot-time idmask.service using {}", bin.display());
    Ok(())
}

fn cmd_disable() -> Result<(), String> {
    require_root("disable");
    mask::disable_boot_service().map_err(|e| e.to_string())?;
    println!("Disabled and removed idmask.service");
    Ok(())
}

//! idmask — reversible, system-wide hardware & system identifier masking CLI for Debian/Kali Linux.

mod config;
mod mask;
mod sys;

use std::env;
use std::path::Path;
use std::process;

use crate::config::{CONFIG_PATH, Config};

const USAGE: &str = "\
idmask — reversible system-wide hardware & system ID masking for Debian/Kali Linux

USAGE:
  idmask status                          Show current visible IDs & mask state
  idmask init [--apply]                  Generate /etc/idmask/config.conf with random IDs
  idmask apply                           Apply all configured masks (bind-mounts, MAC, hostname)
  idmask restore                         Cleanly unmask everything back to real hardware IDs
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
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return;
    };

    let res = match cmd {
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        "status" => mask::print_status().map_err(|e| e.to_string()),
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

fn cmd_init(args: &[String]) -> Result<(), String> {
    require_root("init");
    let apply_now = args.iter().any(|a| a == "--apply");
    let cfg = Config::generate_random().map_err(|e| e.to_string())?;
    cfg.save(Path::new(CONFIG_PATH)).map_err(|e| e.to_string())?;
    println!("Wrote fresh randomized profile to {CONFIG_PATH}");
    if apply_now {
        run_apply(&cfg)?;
    } else {
        println!("Run `sudo idmask apply` to activate or edit {CONFIG_PATH} first.");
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

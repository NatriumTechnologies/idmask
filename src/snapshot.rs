//! Persistent factory/default hardware identifier snapshot saver & verifier.
//!
//! Stores the machine's real unmasked identifiers in `/etc/idmask/defaults.conf`
//! so `restore` can always bring back and verify the true defaults.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::DMI_FIELDS;
use crate::sys::{active_mount_targets, canonical_target, current_hostname};

pub const DEFAULTS_PATH: &str = "/etc/idmask/defaults.conf";
const DMI_ROOT: &str = "/sys/class/dmi/id";
const MACHINE_ID_PATH: &str = "/etc/machine-id";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultsSnapshot {
    pub saved_epoch: u64,
    pub machine_id: Option<String>,
    pub hostname: Option<String>,
    pub nics: BTreeMap<String, String>,
    pub dmi: BTreeMap<String, String>,
}

impl DefaultsSnapshot {
    /// Capture real hardware & system IDs from the live host.
    /// Returns an error if any `idmask` bind-mounts are currently active so a masked
    /// value can never accidentally overwrite the true factory snapshot.
    pub fn capture_real() -> Result<Self, String> {
        let active = active_mount_targets().map_err(|e| e.to_string())?;
        if active.contains(&canonical_target(Path::new(MACHINE_ID_PATH))) {
            return Err("machine_id is currently masked — run `restore` before capturing defaults".into());
        }
        for &field in DMI_FIELDS {
            let p = Path::new(DMI_ROOT).join(field);
            if p.exists() && active.contains(&canonical_target(&p)) {
                return Err(format!(
                    "{field} is currently masked — run `restore` before capturing defaults"
                ));
            }
        }

        let saved_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let machine_id = fs::read_to_string(MACHINE_ID_PATH)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Prefer `/etc/hostname` (persistent default) over transient kernel hostname.
        let hostname = fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| current_hostname().ok());

        let mut nics = BTreeMap::new();
        if let Ok(entries) = fs::read_dir("/sys/class/net") {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if is_virtual_nic(name) {
                    continue;
                }
                if let Ok(addr) = fs::read_to_string(p.join("address")) {
                    let clean = addr.trim().to_string();
                    if !clean.is_empty() && clean != "00:00:00:00:00:00" {
                        nics.insert(name.to_string(), clean);
                    }
                }
            }
        }

        let mut dmi = BTreeMap::new();
        for &field in DMI_FIELDS {
            let p = Path::new(DMI_ROOT).join(field);
            if let Ok(val) = fs::read_to_string(&p) {
                let clean = val.trim().to_string();
                if !clean.is_empty() {
                    dmi.insert(field.to_string(), clean);
                }
            }
        }

        Ok(Self {
            saved_epoch,
            machine_id,
            hostname,
            nics,
            dmi,
        })
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.serialize())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Look up the saved default value for any standard key name.
    pub fn get_key(&self, key: &str) -> Option<&str> {
        match key {
            "machine_id" => self.machine_id.as_deref(),
            "hostname" => self.hostname.as_deref(),
            "mac_wifi" => self
                .nics
                .iter()
                .find(|(k, _)| k.starts_with("wl"))
                .map(|(_, v)| v.as_str()),
            "mac_ethernet" => self
                .nics
                .iter()
                .find(|(k, _)| k.starts_with("eth") || k.starts_with("en"))
                .map(|(_, v)| v.as_str()),
            other => self.dmi.get(other).map(String::as_str),
        }
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str("# idmask factory/default hardware snapshot (auto-saved before masking)\n");
        out.push_str("# Do not edit manually; used to verify and restore true defaults.\n\n");
        out.push_str(&format!("saved_epoch = {}\n", self.saved_epoch));
        if let Some(mid) = &self.machine_id {
            out.push_str(&format!("machine_id = {mid}\n"));
        }
        if let Some(host) = &self.hostname {
            out.push_str(&format!("hostname = {host}\n"));
        }
        for (nic, mac) in &self.nics {
            out.push_str(&format!("nic.{nic} = {mac}\n"));
        }
        out.push('\n');
        for (k, v) in &self.dmi {
            out.push_str(&format!("dmi.{k} = {v}\n"));
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut snap = Self::default();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("line {}: expected key = value", idx + 1));
            };
            let key = k.trim();
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            if key == "saved_epoch" {
                snap.saved_epoch = val.parse().unwrap_or(0);
            } else if key == "machine_id" {
                snap.machine_id = Some(val.to_string());
            } else if key == "hostname" {
                snap.hostname = Some(val.to_string());
            } else if let Some(nic) = key.strip_prefix("nic.") {
                snap.nics.insert(nic.to_string(), val.to_string());
            } else if let Some(dmi_k) = key.strip_prefix("dmi.") {
                snap.dmi.insert(dmi_k.to_string(), val.to_string());
            }
        }
        Ok(snap)
    }
}

pub fn is_virtual_nic(name: &str) -> bool {
    name == "lo"
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
        || name.starts_with("docker")
        || name.starts_with("veth")
        || name.starts_with("br-")
        || name.starts_with("virbr")
}

/// Ensure `/etc/idmask/defaults.conf` exists before any masking occurs.
/// Returns `Ok(true)` if a new snapshot was saved, `Ok(false)` if one already existed.
pub fn ensure_saved() -> Result<bool, String> {
    let path = Path::new(DEFAULTS_PATH);
    if path.exists() {
        return Ok(false);
    }
    let snap = DefaultsSnapshot::capture_real()?;
    snap.save(path).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_snapshot_round_trips() {
        let mut snap = DefaultsSnapshot {
            saved_epoch: 1_765_000_000,
            machine_id: Some("0123456789abcdef0123456789abcdef".into()),
            hostname: Some("kali".into()),
            nics: BTreeMap::new(),
            dmi: BTreeMap::new(),
        };
        snap.nics.insert("eth1".into(), "8c:ae:4c:ab:36:13".into());
        snap.nics.insert("wlan0".into(), "2a:6a:71:8b:d5:11".into());
        snap.dmi
            .insert("product_uuid".into(), "11111111-2222-4333-8444-555555555555".into());
        snap.dmi.insert("board_name".into(), "ROG STRIX".into());

        let text = snap.serialize();
        let parsed = DefaultsSnapshot::parse(&text).expect("parse snapshot");
        assert_eq!(snap, parsed);
        assert_eq!(parsed.get_key("mac_ethernet"), Some("8c:ae:4c:ab:36:13"));
        assert_eq!(parsed.get_key("mac_wifi"), Some("2a:6a:71:8b:d5:11"));
        assert_eq!(parsed.get_key("board_name"), Some("ROG STRIX"));
    }
}

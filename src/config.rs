//! Configuration storage, validation, and realistic identifier generation.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::sys::fill_random;

pub const CONFIG_PATH: &str = "/etc/idmask/config.conf";

pub const ALL_KEYS: &[&str] = &[
    "machine_id",
    "hostname",
    "mac_wifi",
    "mac_ethernet",
    "product_uuid",
    "product_serial",
    "product_name",
    "product_version",
    "product_sku",
    "product_family",
    "board_serial",
    "board_name",
    "board_vendor",
    "chassis_serial",
    "chassis_vendor",
    "sys_vendor",
    "bios_vendor",
    "bios_version",
    "bios_date",
];

/// Supported `/sys/class/dmi/id/*` attributes that can be individually masked.
pub const DMI_FIELDS: &[&str] = &[
    "product_uuid",
    "product_serial",
    "product_name",
    "product_version",
    "product_sku",
    "product_family",
    "board_serial",
    "board_name",
    "board_vendor",
    "chassis_serial",
    "chassis_vendor",
    "sys_vendor",
    "bios_vendor",
    "bios_version",
    "bios_date",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Mask `/etc/machine-id` (and symlinked `/var/lib/dbus/machine-id`) via read-only bind-mount.
    pub machine_id: Option<String>,
    /// Mask live transient hostname.
    pub hostname: Option<String>,
    /// NetworkManager MAC policy for Wi-Fi (`random`, `stable`, or `XX:XX:XX:XX:XX:XX`).
    pub mac_wifi: Option<String>,
    /// NetworkManager MAC policy for Ethernet (`random`, `stable`, or `XX:XX:XX:XX:XX:XX`).
    pub mac_ethernet: Option<String>,
    /// Map of `/sys/class/dmi/id/<key>` -> masked string value.
    pub dmi: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            machine_id: None,
            hostname: None,
            mac_wifi: None,
            mac_ethernet: None,
            dmi: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Generate a fresh, realistic, valid privacy profile.
    pub fn generate_random() -> io::Result<Self> {
        let mut cfg = Self::default();
        cfg.machine_id = Some(gen_machine_id()?);
        cfg.hostname = Some(gen_hostname()?);
        cfg.mac_wifi = Some("random".to_string());
        cfg.mac_ethernet = Some("random".to_string());

        let (vendor, board, product, bios_vendor, bios_ver, bios_date) = pick_hardware_profile()?;
        cfg.dmi.insert("product_uuid".into(), gen_uuid_v4()?);
        cfg.dmi.insert("product_serial".into(), gen_serial("SN", 10)?);
        cfg.dmi.insert("product_name".into(), product.into());
        cfg.dmi.insert("product_version".into(), "1.0".into());
        cfg.dmi.insert("product_sku".into(), gen_serial("SKU", 8)?);
        cfg.dmi.insert("product_family".into(), "Desktop".into());
        cfg.dmi.insert("board_serial".into(), gen_serial("MB", 12)?);
        cfg.dmi.insert("board_name".into(), board.into());
        cfg.dmi.insert("board_vendor".into(), vendor.into());
        cfg.dmi.insert("chassis_serial".into(), gen_serial("CH", 10)?);
        cfg.dmi.insert("chassis_vendor".into(), vendor.into());
        cfg.dmi.insert("sys_vendor".into(), vendor.into());
        cfg.dmi.insert("bios_vendor".into(), bios_vendor.into());
        cfg.dmi.insert("bios_version".into(), bios_ver.into());
        cfg.dmi.insert("bios_date".into(), bios_date.into());
        Ok(cfg)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = self.serialize();
        fs::write(path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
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
            cfg.set_field(key, val)
                .map_err(|e| format!("line {}: {e}", idx + 1))?;
        }
        Ok(cfg)
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str("# idmask configuration (reversible system-wide ID masking)\n");
        out.push_str("# Comment out or leave a value empty to keep the real hardware ID.\n\n");

        out.push_str("# System & Network\n");
        write_opt(&mut out, "machine_id", self.machine_id.as_deref());
        write_opt(&mut out, "hostname", self.hostname.as_deref());
        write_opt(&mut out, "mac_wifi", self.mac_wifi.as_deref());
        write_opt(&mut out, "mac_ethernet", self.mac_ethernet.as_deref());

        out.push_str("\n# DMI / SMBIOS (/sys/class/dmi/id/*)\n");
        for &field in DMI_FIELDS {
            write_opt(&mut out, field, self.dmi.get(field).map(String::as_str));
        }
        out
    }

    /// Read a configured value by key name.
    pub fn get_field(&self, key: &str) -> Option<&str> {
        match key {
            "machine_id" | "machine-id" => self.machine_id.as_deref(),
            "hostname" => self.hostname.as_deref(),
            "mac_wifi" | "mac-wifi" => self.mac_wifi.as_deref(),
            "mac_ethernet" | "mac-ethernet" | "mac_eth" => self.mac_ethernet.as_deref(),
            other => self.dmi.get(other).map(String::as_str),
        }
    }

    /// Randomize a single field by key name (used by the TUI `r` shortcut).
    pub fn randomize_key(&mut self, key: &str) -> Result<String, String> {
        let val = match key {
            "machine_id" => gen_machine_id().map_err(|e| e.to_string())?,
            "hostname" => gen_hostname().map_err(|e| e.to_string())?,
            "mac_wifi" | "mac_ethernet" => gen_mac().map_err(|e| e.to_string())?,
            "product_uuid" => gen_uuid_v4().map_err(|e| e.to_string())?,
            "product_serial" => gen_serial("SN", 10).map_err(|e| e.to_string())?,
            "product_sku" => gen_serial("SKU", 8).map_err(|e| e.to_string())?,
            "board_serial" => gen_serial("MB", 12).map_err(|e| e.to_string())?,
            "chassis_serial" => gen_serial("CH", 10).map_err(|e| e.to_string())?,
            other if DMI_FIELDS.contains(&other) => {
                let fresh = Self::generate_random().map_err(|e| e.to_string())?;
                fresh
                    .dmi
                    .get(other)
                    .cloned()
                    .ok_or_else(|| format!("cannot generate '{other}'"))?
            }
            other => return Err(format!("unknown key '{other}'")),
        };
        self.set_field(key, &val)?;
        Ok(val)
    }

    /// Set a single field with strict validation.
    pub fn set_field(&mut self, key: &str, value: &str) -> Result<(), String> {
        let clean = value.trim();
        match key {
            "machine_id" | "machine-id" => {
                validate_machine_id(clean)?;
                self.machine_id = Some(clean.to_ascii_lowercase());
            }
            "hostname" => {
                validate_hostname(clean)?;
                self.hostname = Some(clean.to_string());
            }
            "mac_wifi" | "mac-wifi" => {
                validate_mac_policy(clean)?;
                self.mac_wifi = Some(clean.to_string());
            }
            "mac_ethernet" | "mac-ethernet" | "mac_eth" => {
                validate_mac_policy(clean)?;
                self.mac_ethernet = Some(clean.to_string());
            }
            "mac" => {
                validate_mac_policy(clean)?;
                self.mac_wifi = Some(clean.to_string());
                self.mac_ethernet = Some(clean.to_string());
            }
            other if DMI_FIELDS.contains(&other) => {
                if other == "product_uuid" {
                    validate_uuid(clean)?;
                    self.dmi.insert(other.to_string(), clean.to_ascii_lowercase());
                } else {
                    validate_dmi_text(clean)?;
                    self.dmi.insert(other.to_string(), clean.to_string());
                }
            }
            unknown => {
                return Err(format!(
                    "unknown key '{unknown}'. Valid keys: machine_id, hostname, mac, mac_wifi, mac_ethernet, {}",
                    DMI_FIELDS.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// Remove (unmask) a single field from the configuration.
    pub fn unset_field(&mut self, key: &str) -> Result<(), String> {
        match key {
            "machine_id" | "machine-id" => self.machine_id = None,
            "hostname" => self.hostname = None,
            "mac_wifi" | "mac-wifi" => self.mac_wifi = None,
            "mac_ethernet" | "mac-ethernet" | "mac_eth" => self.mac_ethernet = None,
            "mac" => {
                self.mac_wifi = None;
                self.mac_ethernet = None;
            }
            other if DMI_FIELDS.contains(&other) => {
                self.dmi.remove(other);
            }
            unknown => return Err(format!("unknown key '{unknown}'")),
        }
        Ok(())
    }

    /// Randomize a specific category or all fields.
    pub fn randomize_target(&mut self, target: &str) -> Result<(), String> {
        match target {
            "all" => {
                *self = Self::generate_random().map_err(|e| e.to_string())?;
            }
            "dmi" => {
                let fresh = Self::generate_random().map_err(|e| e.to_string())?;
                self.dmi = fresh.dmi;
            }
            "uuid" | "product_uuid" => {
                let u = gen_uuid_v4().map_err(|e| e.to_string())?;
                self.dmi.insert("product_uuid".into(), u);
            }
            "serials" => {
                self.dmi.insert("product_serial".into(), gen_serial("SN", 10).map_err(|e| e.to_string())?);
                self.dmi.insert("product_sku".into(), gen_serial("SKU", 8).map_err(|e| e.to_string())?);
                self.dmi.insert("board_serial".into(), gen_serial("MB", 12).map_err(|e| e.to_string())?);
                self.dmi.insert("chassis_serial".into(), gen_serial("CH", 10).map_err(|e| e.to_string())?);
            }
            "machine_id" | "machine-id" => {
                self.machine_id = Some(gen_machine_id().map_err(|e| e.to_string())?);
            }
            "hostname" => {
                self.hostname = Some(gen_hostname().map_err(|e| e.to_string())?);
            }
            "mac" => {
                let w = gen_mac().map_err(|e| e.to_string())?;
                let e = gen_mac().map_err(|e| e.to_string())?;
                self.mac_wifi = Some(w);
                self.mac_ethernet = Some(e);
            }
            other => {
                return Err(format!(
                    "unknown randomize target '{other}'. Use: all, dmi, uuid, serials, machine-id, hostname, mac"
                ));
            }
        }
        Ok(())
    }
}

fn write_opt(out: &mut String, key: &str, val: Option<&str>) {
    match val {
        Some(v) => {
            out.push_str(key);
            out.push_str(" = ");
            out.push_str(v);
            out.push('\n');
        }
        None => {
            out.push_str("# ");
            out.push_str(key);
            out.push_str(" =\n");
        }
    }
}

pub fn validate_uuid(s: &str) -> Result<(), String> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
        || !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!("invalid UUID '{s}' (expected 8-4-4-4-12 hex)"));
    }
    Ok(())
}

pub fn validate_machine_id(s: &str) -> Result<(), String> {
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid machine_id '{s}' (expected 32 hex characters)"));
    }
    Ok(())
}

pub fn validate_hostname(s: &str) -> Result<(), String> {
    if s.is_empty()
        || s.len() > 63
        || s.starts_with('-')
        || s.ends_with('-')
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(format!("invalid hostname '{s}' (1-63 alphanumeric/hyphen chars)"));
    }
    Ok(())
}

pub fn validate_mac_policy(s: &str) -> Result<(), String> {
    if matches!(s, "random" | "stable" | "preserve" | "permanent") {
        return Ok(());
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6
        || !parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!(
            "invalid MAC policy '{s}' (use 'random', 'stable', or XX:XX:XX:XX:XX:XX)"
        ));
    }
    let first = u8::from_str_radix(parts[0], 16).unwrap_or(1);
    if first & 0x01 != 0 {
        return Err(format!(
            "invalid MAC '{s}': multicast bit (LSB of first octet) must be 0"
        ));
    }
    Ok(())
}

pub fn validate_dmi_text(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 128 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid DMI value '{s}' (1-128 printable ASCII chars)"));
    }
    Ok(())
}

pub fn gen_uuid_v4() -> io::Result<String> {
    let mut b = [0u8; 16];
    fill_random(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

pub fn gen_machine_id() -> io::Result<String> {
    let mut b = [0u8; 16];
    fill_random(&mut b)?;
    let mut out = String::with_capacity(32);
    for byte in b {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

/// Generate a valid locally-administered unicast MAC address (bit 1 = 1, bit 0 = 0).
pub fn gen_mac() -> io::Result<String> {
    let mut b = [0u8; 6];
    fill_random(&mut b)?;
    b[0] = (b[0] | 0x02) & 0xfe;
    Ok(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    ))
}

pub fn gen_serial(prefix: &str, digits: usize) -> io::Result<String> {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut raw = vec![0u8; digits];
    fill_random(&mut raw)?;
    let mut out = String::with_capacity(prefix.len() + 1 + digits);
    out.push_str(prefix);
    out.push('-');
    for byte in raw {
        out.push(ALPHABET[(byte as usize) % ALPHABET.len()] as char);
    }
    Ok(out)
}

pub fn gen_hostname() -> io::Result<String> {
    let mut b = [0u8; 3];
    fill_random(&mut b)?;
    Ok(format!("workstation-{:02x}{:02x}{:02x}", b[0], b[1], b[2]))
}

fn pick_hardware_profile()
-> io::Result<(&'static str, &'static str, &'static str, &'static str, &'static str, &'static str)>
{
    const PROFILES: &[(&str, &str, &str, &str, &str, &str)] = &[
        ("ASUSTeK COMPUTER INC.", "PRIME B650-PLUS", "System Product Name", "American Megatrends Inc.", "2413", "03/14/2025"),
        ("Micro-Star International Co., Ltd.", "PRO B760-P WIFI", "MS-7D98", "American Megatrends International, LLC.", "1.A0", "08/22/2025"),
        ("Gigabyte Technology Co., Ltd.", "B650 AORUS ELITE AX", "B650 AORUS ELITE AX", "American Megatrends International, LLC.", "F31", "01/19/2025"),
        ("Dell Inc.", "0X8DXD", "OptiPlex 7010", "Dell Inc.", "1.18.0", "06/11/2025"),
        ("LENOVO", "21HMCTO1WW", "ThinkPad X1 Carbon Gen 11", "LENOVO", "N3XET55W (1.30 )", "05/04/2025"),
    ];
    let mut b = [0u8; 1];
    fill_random(&mut b)?;
    Ok(PROFILES[(b[0] as usize) % PROFILES.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_profile_round_trips_and_validates() {
        let cfg = Config::generate_random().expect("generate");
        let text = cfg.serialize();
        let parsed = Config::parse(&text).expect("parse");
        assert_eq!(cfg, parsed);
        assert!(validate_uuid(cfg.dmi.get("product_uuid").unwrap()).is_ok());
        assert!(validate_machine_id(cfg.machine_id.as_deref().unwrap()).is_ok());
        assert!(validate_hostname(cfg.hostname.as_deref().unwrap()).is_ok());
    }

    #[test]
    fn mac_generator_is_unicast_and_locally_administered() {
        for _ in 0..32 {
            let mac = gen_mac().expect("mac");
            assert!(validate_mac_policy(&mac).is_ok());
            let first = u8::from_str_radix(&mac[0..2], 16).unwrap();
            assert_eq!(first & 0x01, 0, "must be unicast");
            assert_eq!(first & 0x02, 0x02, "must be locally administered");
        }
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert!(validate_uuid("not-a-uuid").is_err());
        assert!(validate_machine_id("1234").is_err());
        assert!(validate_mac_policy("01:22:33:44:55:66").is_err()); // multicast
        assert!(validate_hostname("-bad").is_err());
        assert!(validate_dmi_text("line1\nline2").is_err());
    }
}

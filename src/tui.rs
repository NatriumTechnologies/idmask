//! Full-screen, zero-dependency interactive terminal UI (`idmask ui`).

use std::env;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::config::{CONFIG_PATH, Config};
use crate::mask::{IdRow, RowState, apply, collect_rows, disable_boot_service, enable_boot_service, is_boot_enabled, restore};
use crate::snapshot::{DEFAULTS_PATH, DefaultsSnapshot};
use crate::sys::{RawTerminal, is_interactive_tty, is_root, stdin_ready, terminal_size};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Esc,
    Backspace,
    Delete,
    Char(char),
    CtrlC,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Info,
    Ok,
    Warn,
    Err,
}

struct EditModal {
    key: &'static str,
    buf: String,
    err: Option<String>,
}

struct App {
    cfg: Config,
    defaults: Option<DefaultsSnapshot>,
    rows: Vec<IdRow>,
    selected: usize,
    scroll: usize,
    boot_enabled: bool,
    root: bool,
    toast: (Tone, String),
    edit: Option<EditModal>,
}

impl App {
    fn new() -> Self {
        let root = is_root();
        let cfg = Config::load(Path::new(CONFIG_PATH)).unwrap_or_default();
        let defaults = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH)).ok();
        let rows = collect_rows(&cfg, defaults.as_ref());
        let boot_enabled = is_boot_enabled();
        let toast = if !root {
            (
                Tone::Warn,
                "Read-only preview — launch with `sudo idmask ui` to edit, apply, backup, or restore".into(),
            )
        } else if defaults.is_none() {
            (
                Tone::Info,
                "Press [s] to save factory defaults snapshot, [R] to randomize all, [a] to apply".into(),
            )
        } else {
            (
                Tone::Ok,
                "Factory defaults saved — [e] edit  [r/R] randomize  [a] apply  [x] restore defaults".into(),
            )
        };
        Self {
            cfg,
            defaults,
            rows,
            selected: 0,
            scroll: 0,
            boot_enabled,
            root,
            toast,
            edit: None,
        }
    }

    fn refresh(&mut self) {
        self.defaults = DefaultsSnapshot::load(Path::new(DEFAULTS_PATH)).ok();
        self.rows = collect_rows(&self.cfg, self.defaults.as_ref());
        self.boot_enabled = is_boot_enabled();
        if !self.rows.is_empty() && self.selected >= self.rows.len() {
            self.selected = self.rows.len() - 1;
        }
    }

    fn require_root_toast(&mut self, action: &str) -> bool {
        if self.root {
            true
        } else {
            self.toast = (
                Tone::Err,
                format!("Cannot {action} without root — run `sudo idmask ui`"),
            );
            false
        }
    }

    fn save_config(&mut self) -> bool {
        match self.cfg.save(Path::new(CONFIG_PATH)) {
            Ok(()) => true,
            Err(e) => {
                self.toast = (Tone::Err, format!("Failed saving {CONFIG_PATH}: {e}"));
                false
            }
        }
    }

    fn handle_key(&mut self, key: Key) -> bool {
        if self.edit.is_some() {
            return self.handle_edit_key(key);
        }

        match key {
            Key::Char('q') | Key::Esc | Key::CtrlC => return false,
            Key::Up | Key::Char('k') => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
            }
            Key::Down | Key::Char('j') => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
            }
            Key::Home => self.selected = 0,
            Key::End => {
                if !self.rows.is_empty() {
                    self.selected = self.rows.len() - 1;
                }
            }
            Key::PageUp => self.selected = self.selected.saturating_sub(8),
            Key::PageDown => {
                if !self.rows.is_empty() {
                    self.selected = (self.selected + 8).min(self.rows.len() - 1);
                }
            }
            Key::Enter | Key::Char('e') => {
                if !self.require_root_toast("edit values") {
                    return true;
                }
                if let Some(row) = self.rows.get(self.selected) {
                    let initial = row
                        .configured_value
                        .clone()
                        .unwrap_or_else(|| {
                            if row.live_value.starts_with('<') {
                                String::new()
                            } else {
                                row.live_value.clone()
                            }
                        });
                    self.edit = Some(EditModal {
                        key: row.key,
                        buf: initial,
                        err: None,
                    });
                }
            }
            Key::Char('r') => {
                if !self.require_root_toast("randomize") {
                    return true;
                }
                if let Some(row) = self.rows.get(self.selected) {
                    let k = row.key;
                    match self.cfg.randomize_key(k) {
                        Ok(val) => {
                            if self.save_config() {
                                self.toast = (
                                    Tone::Info,
                                    format!("Staged random {k} = {val} (press [a] to apply)"),
                                );
                            }
                        }
                        Err(e) => self.toast = (Tone::Err, e),
                    }
                    self.refresh();
                }
            }
            Key::Char('R') => {
                if !self.require_root_toast("randomize all") {
                    return true;
                }
                match Config::generate_random() {
                    Ok(fresh) => {
                        self.cfg = fresh;
                        if self.save_config() {
                            self.toast = (
                                Tone::Info,
                                "Staged fresh randomized profile for all IDs (press [a] to apply)".into(),
                            );
                        }
                    }
                    Err(e) => self.toast = (Tone::Err, format!("Randomize failed: {e}")),
                }
                self.refresh();
            }
            Key::Char('u') | Key::Delete => {
                if !self.require_root_toast("unset field") {
                    return true;
                }
                if let Some(row) = self.rows.get(self.selected) {
                    let k = row.key;
                    let _ = self.cfg.unset_field(k);
                    if self.save_config() {
                        self.toast = (
                            Tone::Info,
                            format!("Unset {k} in config (press [a] to apply unmask)"),
                        );
                    }
                    self.refresh();
                }
            }
            Key::Char('a') => {
                if !self.require_root_toast("apply masks") {
                    return true;
                }
                if !self.save_config() {
                    return true;
                }
                match apply(&self.cfg) {
                    Ok(rep) => {
                        let extra = if rep.defaults_auto_saved {
                            " + auto-saved factory defaults"
                        } else {
                            ""
                        };
                        self.toast = (
                            Tone::Ok,
                            format!(
                                "Applied: {} DMI, machine_id={}, hostname={}, mac={}{}",
                                rep.dmi_masked,
                                if rep.machine_id_masked { "on" } else { "off" },
                                if rep.hostname_masked { "on" } else { "off" },
                                if rep.nm_mac_written { "on" } else { "off" },
                                extra
                            ),
                        );
                    }
                    Err(e) => self.toast = (Tone::Err, format!("Apply failed: {e}")),
                }
                self.refresh();
            }
            Key::Char('x') => {
                if !self.require_root_toast("restore defaults") {
                    return true;
                }
                match restore() {
                    Ok(rep) => {
                        let verify = if rep.verified_matches + rep.verified_mismatches > 0 {
                            format!(
                                " | verified {}/{} match saved defaults",
                                rep.verified_matches,
                                rep.verified_matches + rep.verified_mismatches
                            )
                        } else {
                            String::new()
                        };
                        self.toast = (
                            Tone::Ok,
                            format!(
                                "Restored defaults: {} mount(s) removed, host={}{}",
                                rep.unmounted,
                                rep.hostname_restored.as_deref().unwrap_or("unchanged"),
                                verify
                            ),
                        );
                    }
                    Err(e) => self.toast = (Tone::Err, format!("Restore failed: {e}")),
                }
                self.refresh();
            }
            Key::Char('s') => {
                if !self.require_root_toast("save defaults") {
                    return true;
                }
                match DefaultsSnapshot::capture_real() {
                    Ok(snap) => match snap.save(Path::new(DEFAULTS_PATH)) {
                        Ok(()) => {
                            self.toast = (
                                Tone::Ok,
                                format!(
                                    "Saved factory defaults snapshot to {DEFAULTS_PATH} ({} DMI, {} NIC)",
                                    snap.dmi.len(),
                                    snap.nics.len()
                                ),
                            );
                        }
                        Err(e) => self.toast = (Tone::Err, format!("Save failed: {e}")),
                    },
                    Err(e) => self.toast = (Tone::Warn, e),
                }
                self.refresh();
            }
            Key::Char('b') => {
                if !self.require_root_toast("toggle boot service") {
                    return true;
                }
                if self.boot_enabled {
                    match disable_boot_service() {
                        Ok(()) => self.toast = (Tone::Info, "Disabled boot persistence (idmask.service)".into()),
                        Err(e) => self.toast = (Tone::Err, format!("Disable failed: {e}")),
                    }
                } else {
                    match env::current_exe().and_then(|bin| enable_boot_service(&bin)) {
                        Ok(()) => self.toast = (Tone::Ok, "Enabled boot persistence (idmask.service)".into()),
                        Err(e) => self.toast = (Tone::Err, format!("Enable failed: {e}")),
                    }
                }
                self.refresh();
            }
            _ => {}
        }
        true
    }

    fn handle_edit_key(&mut self, key: Key) -> bool {
        match key {
            Key::CtrlC => return false,
            Key::Esc => {
                self.edit = None;
                self.toast = (Tone::Info, "Edit cancelled".into());
            }
            Key::Backspace => {
                if let Some(m) = self.edit.as_mut() {
                    m.buf.pop();
                    m.err = None;
                }
            }
            Key::Enter => {
                let (k, val) = {
                    let m = self.edit.as_ref().unwrap();
                    (m.key, m.buf.trim().to_string())
                };
                if val.is_empty() {
                    let _ = self.cfg.unset_field(k);
                    self.edit = None;
                    if self.save_config() {
                        self.toast = (Tone::Info, format!("Cleared {k} (press [a] to apply)"));
                    }
                    self.refresh();
                } else {
                    match self.cfg.set_field(k, &val) {
                        Ok(()) => {
                            self.edit = None;
                            if self.save_config() {
                                self.toast = (
                                    Tone::Ok,
                                    format!("Updated {k} = {val} (press [a] to apply)"),
                                );
                            }
                            self.refresh();
                        }
                        Err(err) => {
                            if let Some(m) = self.edit.as_mut() {
                                m.err = Some(err);
                            }
                        }
                    }
                }
            }
            Key::Char(ch) if ch.is_ascii() && !ch.is_control() => {
                if let Some(m) = self.edit.as_mut() {
                    if m.buf.len() < 96 {
                        m.buf.push(ch);
                        m.err = None;
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn render(&mut self) -> io::Result<()> {
        let (cols, rows) = terminal_size();
        let inner = cols.saturating_sub(2);
        let masked_count = self
            .rows
            .iter()
            .filter(|r| r.state == RowState::Masked)
            .count();
        let staged_count = self
            .rows
            .iter()
            .filter(|r| r.state == RowState::Staged)
            .count();

        // Reserve rows: header(3) + colheader(2) + inspector(5) + toast(1) + footer(2) = 13
        let table_height = rows.saturating_sub(13).max(4);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + table_height {
            self.scroll = self.selected + 1 - table_height;
        }

        let mut buf = String::with_capacity(8192);
        buf.push_str("\x1b[H");

        // Top border
        let _ = writeln!(buf, "\x1b[36m╭{}╮\x1b[0m\x1b[K", "─".repeat(inner));

        // Title bar
        let role_badge = if self.root {
            "\x1b[1;32mROOT\x1b[0m"
        } else {
            "\x1b[1;33mREAD-ONLY\x1b[0m"
        };
        let def_badge = if self.defaults.is_some() {
            "\x1b[32mSAVED\x1b[0m"
        } else {
            "\x1b[33mMISSING\x1b[0m"
        };
        let boot_badge = if self.boot_enabled {
            "\x1b[32mON\x1b[0m"
        } else {
            "\x1b[90mOFF\x1b[0m"
        };
        let left_title = " \x1b[1;37midmask\x1b[0m \x1b[90mv0.2.0\x1b[0m  Debian/Kali HWID Mask";
        let right_plain = format!(
            "[{}]  Defaults:{}  Boot:{}  Masked:{}/{}  Staged:{} ",
            if self.root { "ROOT" } else { "READ-ONLY" },
            if self.defaults.is_some() { "SAVED" } else { "MISSING" },
            if self.boot_enabled { "ON" } else { "OFF" },
            masked_count,
            self.rows.len(),
            staged_count
        );
        let right_colored = format!(
            "[{role_badge}]  Defaults:{def_badge}  Boot:{boot_badge}  Masked:\x1b[32m{masked_count}\x1b[0m/{}  Staged:\x1b[33m{staged_count}\x1b[0m ",
            self.rows.len()
        );
        let left_plain_len = 36usize;
        let pad = inner.saturating_sub(left_plain_len + right_plain.len());
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m{}{}{}\x1b[36m│\x1b[0m\x1b[K",
            left_title,
            " ".repeat(pad),
            if left_plain_len + right_plain.len() <= inner {
                right_colored
            } else {
                String::new()
            }
        );

        // Divider
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));

        // Column widths
        let w_key = 17usize;
        let w_state = 9usize;
        let remain = inner.saturating_sub(w_key + w_state + 7);
        let w_live = (remain * 55 / 100).max(16);
        let w_def = remain.saturating_sub(w_live).max(12);

        // Column headers
        let hdr = format!(
            " {:<w_key$} {:<w_state$} {:<w_live$} {:<w_def$}",
            "IDENTIFIER", "STATE", "LIVE / STAGED VALUE", "SAVED DEFAULT"
        );
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m\x1b[1;90m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
            fit(&hdr, inner)
        );
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));

        // Table rows
        for idx in 0..table_height {
            let row_idx = self.scroll + idx;
            if let Some(row) = self.rows.get(row_idx) {
                let is_sel = row_idx == self.selected;
                let (state_str, state_color) = match row.state {
                    RowState::Masked => ("MASKED", "\x1b[1;32m"),
                    RowState::Staged => ("STAGED", "\x1b[1;33m"),
                    RowState::Real => ("REAL", "\x1b[90m"),
                };
                let shown_val = match row.state {
                    RowState::Staged => row
                        .configured_value
                        .as_deref()
                        .unwrap_or(&row.live_value),
                    _ => &row.live_value,
                };
                let def_str = row.default_value.as_deref().unwrap_or("—");

                let key_col = fit(row.key, w_key);
                let live_col = fit(shown_val, w_live);
                let def_col = fit(def_str, w_def);
                let cursor_mark = if is_sel { "▸" } else { " " };

                let content_len = 2 + w_key + 1 + w_state + 1 + w_live + 1 + w_def;
                let trail = inner.saturating_sub(content_len);

                if is_sel {
                    let _ = writeln!(
                        buf,
                        "\x1b[36m│\x1b[0m\x1b[44;97m{cursor_mark} {key_col} {state_str:<w_state$} {live_col} {def_col}{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
                        " ".repeat(trail)
                    );
                } else {
                    let _ = writeln!(
                        buf,
                        "\x1b[36m│\x1b[0m{cursor_mark} \x1b[37m{key_col}\x1b[0m {state_color}{state_str:<w_state$}\x1b[0m {live_col} \x1b[90m{def_col}\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K",
                        " ".repeat(trail)
                    );
                }
            } else {
                let _ = writeln!(
                    buf,
                    "\x1b[36m│\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K",
                    " ".repeat(inner)
                );
            }
        }

        // Inspector section
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));
        if let Some(row) = self.rows.get(self.selected) {
            let l1 = format!(" Selected : {}   Live: {}", row.key, row.live_value);
            let l2 = format!(
                " Config   : {}",
                row.configured_value.as_deref().unwrap_or("<real hardware ID>")
            );
            let l3 = format!(
                " Default  : {}",
                row.default_value
                    .as_deref()
                    .unwrap_or("<not saved yet — press [s]>")
            );
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m\x1b[1;37m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K", fit(&l1, inner));
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m\x1b[33m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K", fit(&l2, inner));
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m\x1b[90m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K", fit(&l3, inner));
        } else {
            for _ in 0..3 {
                let _ = writeln!(buf, "\x1b[36m│\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K", " ".repeat(inner));
            }
        }

        // Toast bar
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));
        let (tone_col, prefix) = match self.toast.0 {
            Tone::Ok => ("\x1b[1;32m", " ✓ "),
            Tone::Info => ("\x1b[1;36m", " ℹ "),
            Tone::Warn => ("\x1b[1;33m", " ! "),
            Tone::Err => ("\x1b[1;31m", " ✗ "),
        };
        let toast_line = format!("{prefix}{}", self.toast.1);
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m{tone_col}{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
            fit(&toast_line, inner)
        );

        // Footer keybindings
        let keys_help = " [↑↓] Nav  [e/Enter] Edit  [r] Rand  [R] Rand All  [u] Unset  [a] Apply  [x] Restore  [s] Save Def  [b] Boot  [q] Quit";
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m\x1b[7m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
            fit(keys_help, inner)
        );
        let _ = write!(buf, "\x1b[36m╰{}╯\x1b[0m\x1b[J", "─".repeat(inner));

        // Centered Edit Modal overlay
        if let Some(modal) = &self.edit {
            let mw = cols.saturating_sub(10).clamp(44, 72);
            let mi = mw - 2;
            let top = rows / 2 - 3;
            let left = (cols.saturating_sub(mw)) / 2 + 1;
            let title = format!(" Edit {} (empty = use real default) ", modal.key);
            let input_shown = format!(" > {}_", modal.buf);
            let err_line = modal
                .err
                .as_deref()
                .map(|e| format!(" ✗ {e}"))
                .unwrap_or_else(|| " [Enter] Save   [Esc] Cancel".into());
            let err_col = if modal.err.is_some() { "\x1b[1;31m" } else { "\x1b[90m" };

            let _ = write!(buf, "\x1b[{};{}H\x1b[1;33m╭{}╮\x1b[0m", top, left, "─".repeat(mi));
            let _ = write!(buf, "\x1b[{};{}H\x1b[1;33m│\x1b[0m\x1b[40;1;37m{}\x1b[0m\x1b[1;33m│\x1b[0m", top + 1, left, fit(&title, mi));
            let _ = write!(buf, "\x1b[{};{}H\x1b[1;33m│\x1b[0m\x1b[40;97m{}\x1b[0m\x1b[1;33m│\x1b[0m", top + 2, left, fit(&input_shown, mi));
            let _ = write!(buf, "\x1b[{};{}H\x1b[1;33m│\x1b[0m\x1b[40m{err_col}{}\x1b[0m\x1b[1;33m│\x1b[0m", top + 3, left, fit(&err_line, mi));
            let _ = write!(buf, "\x1b[{};{}H\x1b[1;33m╰{}╯\x1b[0m", top + 4, left, "─".repeat(mi));
        }

        let mut out = io::stdout();
        out.write_all(buf.as_bytes())?;
        out.flush()
    }
}

/// Truncate or right-pad a string to exact display width `width` (in chars).
fn fit(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count == width {
        s.to_string()
    } else if count < width {
        let mut out = String::with_capacity(s.len() + (width - count));
        out.push_str(s);
        for _ in 0..(width - count) {
            out.push(' ');
        }
        out
    } else if width <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(width - 1).collect();
        out.push('…');
        out
    }
}

fn read_key(stdin: &mut io::Stdin) -> io::Result<Key> {
    let mut b = [0u8; 1];
    stdin.read_exact(&mut b)?;
    match b[0] {
        3 => Ok(Key::CtrlC),
        13 | 10 => Ok(Key::Enter),
        127 | 8 => Ok(Key::Backspace),
        27 => {
            // If no follow-up byte arrives within 25ms, treat as a plain Esc press.
            if !stdin_ready(25) {
                return Ok(Key::Esc);
            }
            let mut seq = [0u8; 2];
            if stdin.read(&mut seq[0..1]).unwrap_or(0) == 0 || seq[0] != b'[' {
                return Ok(Key::Esc);
            }
            if !stdin_ready(25) || stdin.read(&mut seq[1..2]).unwrap_or(0) == 0 {
                return Ok(Key::Esc);
            }
            match seq[1] {
                b'A' => Ok(Key::Up),
                b'B' => Ok(Key::Down),
                b'H' => Ok(Key::Home),
                b'F' => Ok(Key::End),
                b'3' | b'5' | b'6' => {
                    if stdin_ready(25) {
                        let mut tilde = [0u8; 1];
                        let _ = stdin.read(&mut tilde);
                    }
                    match seq[1] {
                        b'3' => Ok(Key::Delete),
                        b'5' => Ok(Key::PageUp),
                        b'6' => Ok(Key::PageDown),
                        _ => Ok(Key::Unknown),
                    }
                }
                _ => Ok(Key::Unknown),
            }
        }
        ch if (0x20..=0x7e).contains(&ch) => Ok(Key::Char(ch as char)),
        _ => Ok(Key::Unknown),
    }
}

/// Launch the interactive full-screen terminal UI.
pub fn run() -> Result<(), String> {
    if !is_interactive_tty() {
        return Err("`idmask ui` requires an interactive terminal (TTY)".into());
    }
    let _guard = RawTerminal::enter().map_err(|e| format!("failed to enter raw mode: {e}"))?;
    let mut app = App::new();
    let mut stdin = io::stdin();

    loop {
        app.render().map_err(|e| e.to_string())?;
        let key = read_key(&mut stdin).map_err(|e| e.to_string())?;
        if !app.handle_key(key) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_pads_and_truncates_cleanly() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abcd", 4), "abcd");
    }
}

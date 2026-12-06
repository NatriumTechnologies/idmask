//! Full-screen, zero-dependency, beginner-friendly interactive terminal UI (`idmask`).
//!
//! Simple numbered action buttons (`1`–`6`) at the top + scrollable ID list below
//! where `Space` toggles any single ID ON/OFF live and `Enter` edits its value.

use std::env;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::config::{CONFIG_PATH, Config};
use crate::mask::{
    IdRow, RowState, apply, collect_rows, disable_boot_service, enable_boot_service,
    is_boot_enabled, restore,
};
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
    Space,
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
        let masked_count = rows.iter().filter(|r| r.state == RowState::Masked).count();

        let toast = if !root {
            (
                Tone::Warn,
                "Read-only preview — run `sudo idmask` to turn masking ON/OFF or edit IDs".into(),
            )
        } else if masked_count > 0 {
            (
                Tone::Ok,
                format!(
                    "Masking is ON ({masked_count} active). Press [2] to restore real IDs, [3] for new random IDs, or [Space] to toggle a row."
                ),
            )
        } else {
            (
                Tone::Info,
                "Masking is OFF (real IDs active). Press [1] to mask all IDs, or [↑/↓] + [Space] to mask one.".into(),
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
                format!("Cannot {action} without root — run `sudo idmask`"),
            );
            false
        }
    }

    fn save_and_apply(&mut self, ok_msg: String) {
        if let Err(e) = self.cfg.save(Path::new(CONFIG_PATH)) {
            self.toast = (Tone::Err, format!("Failed saving {CONFIG_PATH}: {e}"));
            return;
        }
        match apply(&self.cfg) {
            Ok(rep) => {
                let extra = if rep.defaults_auto_saved {
                    " (factory defaults auto-saved!)"
                } else {
                    ""
                };
                self.toast = (Tone::Ok, format!("{ok_msg}{extra}"));
            }
            Err(e) => self.toast = (Tone::Err, format!("Apply failed: {e}")),
        }
        self.refresh();
    }

    fn action_mask_all(&mut self) {
        if !self.require_root_toast("mask IDs") {
            return;
        }
        // If config is empty, generate a fresh randomized profile automatically.
        if self.cfg.dmi.is_empty()
            && self.cfg.machine_id.is_none()
            && self.cfg.hostname.is_none()
            && self.cfg.mac_wifi.is_none()
            && self.cfg.mac_ethernet.is_none()
        {
            match Config::generate_random() {
                Ok(fresh) => self.cfg = fresh,
                Err(e) => {
                    self.toast = (Tone::Err, format!("Failed generating IDs: {e}"));
                    return;
                }
            }
        }
        self.save_and_apply("All configured hardware IDs are now MASKED (ON)".into());
    }

    fn action_restore_all(&mut self) {
        if !self.require_root_toast("restore defaults") {
            return;
        }
        match restore() {
            Ok(rep) => {
                let verify = if rep.verified_matches + rep.verified_mismatches > 0 {
                    format!(
                        " — verified {}/{} match factory defaults",
                        rep.verified_matches,
                        rep.verified_matches + rep.verified_mismatches
                    )
                } else {
                    String::new()
                };
                self.toast = (
                    Tone::Ok,
                    format!("Masking OFF — restored real hardware IDs{verify}"),
                );
            }
            Err(e) => self.toast = (Tone::Err, format!("Restore failed: {e}")),
        }
        self.refresh();
    }

    fn action_new_random_all(&mut self) {
        if !self.require_root_toast("randomize IDs") {
            return;
        }
        match Config::generate_random() {
            Ok(fresh) => {
                self.cfg = fresh;
                self.save_and_apply("Generated and applied brand-new random hardware IDs".into());
            }
            Err(e) => self.toast = (Tone::Err, format!("Randomize failed: {e}")),
        }
    }

    fn action_toggle_boot(&mut self) {
        if !self.require_root_toast("toggle auto-start") {
            return;
        }
        if self.boot_enabled {
            match disable_boot_service() {
                Ok(()) => self.toast = (Tone::Info, "Auto-start on boot turned OFF".into()),
                Err(e) => self.toast = (Tone::Err, format!("Disable failed: {e}")),
            }
        } else {
            match env::current_exe().and_then(|bin| enable_boot_service(&bin)) {
                Ok(()) => {
                    self.toast = (
                        Tone::Ok,
                        "Auto-start on boot turned ON (idmask.service enabled)".into(),
                    )
                }
                Err(e) => self.toast = (Tone::Err, format!("Enable failed: {e}")),
            }
        }
        self.refresh();
    }

    fn action_toggle_selected(&mut self) {
        if !self.require_root_toast("toggle ID") {
            return;
        }
        let Some(row) = self.rows.get(self.selected).cloned() else {
            return;
        };
        let k = row.key;
        if row.state == RowState::Masked {
            // Turn this single ID OFF (back to real hardware value)
            let _ = self.cfg.unset_field(k);
            self.save_and_apply(format!("Unmasked {k} — now showing real hardware value"));
        } else {
            // Turn this single ID ON (use existing staged value or generate one)
            if self.cfg.get_field(k).is_none() {
                if let Err(e) = self.cfg.randomize_key(k) {
                    self.toast = (Tone::Err, e);
                    return;
                }
            }
            let val = self.cfg.get_field(k).unwrap_or("").to_string();
            self.save_and_apply(format!("Masked {k} = {val}"));
        }
    }

    fn action_edit_selected(&mut self) {
        if !self.require_root_toast("edit value") {
            return;
        }
        if let Some(row) = self.rows.get(self.selected) {
            let initial = row.configured_value.clone().unwrap_or_else(|| {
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

    fn action_save_defaults(&mut self) {
        if !self.require_root_toast("save defaults") {
            return;
        }
        match DefaultsSnapshot::capture_real() {
            Ok(snap) => match snap.save(Path::new(DEFAULTS_PATH)) {
                Ok(()) => {
                    self.toast = (
                        Tone::Ok,
                        format!(
                            "Saved factory defaults snapshot ({} DMI, {} NICs)",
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

    fn handle_key(&mut self, key: Key) -> bool {
        if self.edit.is_some() {
            return self.handle_edit_key(key);
        }

        match key {
            Key::Char('q') | Key::Char('6') | Key::Esc | Key::CtrlC => return false,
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
            // Numbered action buttons (1-6) + legacy letter aliases
            Key::Char('1') | Key::Char('a') => self.action_mask_all(),
            Key::Char('2') | Key::Char('x') => self.action_restore_all(),
            Key::Char('3') | Key::Char('R') => self.action_new_random_all(),
            Key::Char('4') | Key::Char('b') => self.action_toggle_boot(),
            Key::Char('5') | Key::Enter | Key::Char('e') => self.action_edit_selected(),
            Key::Space => self.action_toggle_selected(),
            Key::Char('r') => {
                if !self.require_root_toast("randomize row") {
                    return true;
                }
                if let Some(row) = self.rows.get(self.selected) {
                    let k = row.key;
                    match self.cfg.randomize_key(k) {
                        Ok(val) => {
                            self.save_and_apply(format!("Randomized & applied {k} = {val}"));
                        }
                        Err(e) => self.toast = (Tone::Err, e),
                    }
                }
            }
            Key::Char('u') | Key::Delete => {
                if !self.require_root_toast("unmask row") {
                    return true;
                }
                if let Some(row) = self.rows.get(self.selected) {
                    let k = row.key;
                    let _ = self.cfg.unset_field(k);
                    self.save_and_apply(format!("Unmasked {k} — reverted to real hardware value"));
                }
            }
            Key::Char('s') => self.action_save_defaults(),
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
                    self.save_and_apply(format!("Cleared {k} — reverted to real hardware value"));
                } else {
                    match self.cfg.set_field(k, &val) {
                        Ok(()) => {
                            self.edit = None;
                            self.save_and_apply(format!("Saved & applied {k} = {val}"));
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

        // Exact non-table lines:
        // 1: top border
        // 2: title + status bar
        // 3: divider
        // 4: action menu bar (1-6)
        // 5: divider
        // 6: column header
        // 7: divider
        // ... table_height rows ...
        // 8: divider
        // 9-10: selected row inspector (2 lines)
        // 11: divider
        // 12: toast message
        // 13: bottom help + border (2 lines -> total fixed = 14)
        let table_height = rows.saturating_sub(14).max(4);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + table_height {
            self.scroll = self.selected + 1 - table_height;
        }

        let mut buf = String::with_capacity(8192);
        buf.push_str("\x1b[H");

        // 1. Top border
        let _ = writeln!(buf, "\x1b[36m╭{}╮\x1b[0m\x1b[K", "─".repeat(inner));

        // 2. Title & protection banner (exact char count to never wrap!)
        let left_plain = format!(
            " idmask v0.3.0  |  STATUS: {}",
            if masked_count > 0 {
                format!("ON ({masked_count}/{} MASKED)", self.rows.len())
            } else {
                "OFF (REAL IDs)".into()
            }
        );
        let left_colored = format!(
            " \x1b[1;37midmask\x1b[0m \x1b[90mv0.3.0\x1b[0m  |  STATUS: {}",
            if masked_count > 0 {
                format!("\x1b[1;32mON ({masked_count}/{} MASKED)\x1b[0m", self.rows.len())
            } else {
                "\x1b[1;33mOFF (REAL IDs)\x1b[0m".into()
            }
        );
        let right_plain = format!(
            "Defaults:{}  Boot:{}  [{}] ",
            if self.defaults.is_some() { "SAVED" } else { "NONE" },
            if self.boot_enabled { "ON" } else { "OFF" },
            if self.root { "ROOT" } else { "VIEW" }
        );
        let right_colored = format!(
            "Defaults:{}  Boot:{}  [{}] ",
            if self.defaults.is_some() { "\x1b[32mSAVED\x1b[0m" } else { "\x1b[33mNONE\x1b[0m" },
            if self.boot_enabled { "\x1b[32mON\x1b[0m" } else { "\x1b[90mOFF\x1b[0m" },
            if self.root { "\x1b[1;32mROOT\x1b[0m" } else { "\x1b[1;33mVIEW\x1b[0m" }
        );
        let lp = left_plain.chars().count();
        let rp = right_plain.chars().count();
        if lp + rp <= inner {
            let _ = writeln!(
                buf,
                "\x1b[36m│\x1b[0m{}{}{}\x1b[36m│\x1b[0m\x1b[K",
                left_colored,
                " ".repeat(inner - lp - rp),
                right_colored
            );
        } else {
            let _ = writeln!(
                buf,
                "\x1b[36m│\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K",
                fit(&left_plain, inner)
            );
        }

        // 3. Divider
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));

        // 4. Easy numbered Action Bar (1-6)
        let boot_lbl = if self.boot_enabled { "ON " } else { "OFF" };
        let menu_plain = format!(
            " [1] Mask All  [2] Restore Real  [3] New Random  [4] Boot:{boot_lbl}  [5] Edit  [6] Quit"
        );
        let menu_colored = format!(
            " \x1b[1;42;30m 1 \x1b[0m Mask All  \x1b[1;43;30m 2 \x1b[0m Restore Real  \x1b[1;46;30m 3 \x1b[0m New Random  \x1b[1;45;37m 4 \x1b[0m Boot:{boot_lbl}  \x1b[1;44;37m 5 \x1b[0m Edit  \x1b[1;41;37m 6 \x1b[0m Quit"
        );
        let mp = menu_plain.chars().count();
        if mp <= inner {
            let _ = writeln!(
                buf,
                "\x1b[36m│\x1b[0m{}{}\x1b[36m│\x1b[0m\x1b[K",
                menu_colored,
                " ".repeat(inner - mp)
            );
        } else {
            let _ = writeln!(
                buf,
                "\x1b[36m│\x1b[0m\x1b[1;37m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
                fit(&menu_plain, inner)
            );
        }

        // 5. Divider
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));

        // 6. Column headers
        let w_key = 17usize;
        let w_state = 8usize;
        let remain = inner.saturating_sub(w_key + w_state + 6);
        let w_live = (remain * 55 / 100).max(16);
        let w_def = remain.saturating_sub(w_live).max(12);
        let hdr = format!(
            "  {:<w_key$} {:<w_state$} {:<w_live$} {:<w_def$}",
            "HARDWARE ID", "STATUS", "CURRENT VALUE", "REAL DEFAULT"
        );
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m\x1b[1;90m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
            fit(&hdr, inner)
        );
        // 7. Divider
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));

        // Table rows
        for idx in 0..table_height {
            let row_idx = self.scroll + idx;
            if let Some(row) = self.rows.get(row_idx) {
                let is_sel = row_idx == self.selected;
                let (state_str, state_color) = match row.state {
                    RowState::Masked => ("ON ", "\x1b[1;32m"),
                    RowState::Staged => ("READY", "\x1b[1;33m"),
                    RowState::Real => ("OFF", "\x1b[90m"),
                };
                let shown_val = if row.state == RowState::Masked {
                    &row.live_value
                } else {
                    row.configured_value.as_deref().unwrap_or(&row.live_value)
                };
                let def_str = row.default_value.as_deref().unwrap_or("—");

                let key_col = fit(row.key, w_key);
                let state_col = fit(state_str, w_state);
                let live_col = fit(shown_val, w_live);
                let def_col = fit(def_str, w_def);
                let cursor_mark = if is_sel { "▸" } else { " " };

                let content_len = 2 + w_key + 1 + w_state + 1 + w_live + 1 + w_def;
                let trail = inner.saturating_sub(content_len);

                if is_sel {
                    let _ = writeln!(
                        buf,
                        "\x1b[36m│\x1b[0m\x1b[44;97m{cursor_mark} {key_col} {state_col} {live_col} {def_col}{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
                        " ".repeat(trail)
                    );
                } else {
                    let _ = writeln!(
                        buf,
                        "\x1b[36m│\x1b[0m{cursor_mark} \x1b[37m{key_col}\x1b[0m {state_color}{state_col}\x1b[0m {live_col} \x1b[90m{def_col}\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K",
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

        // 8-10. Compact Selected Row Inspector (2 lines)
        let _ = writeln!(buf, "\x1b[36m├{}┤\x1b[0m\x1b[K", "─".repeat(inner));
        if let Some(row) = self.rows.get(self.selected) {
            let l1 = format!(" Selected: {}  |  Live Now: {}", row.key, row.live_value);
            let l2 = format!(
                " Factory Default: {}  |  Staged: {}",
                row.default_value.as_deref().unwrap_or("<not saved>"),
                row.configured_value.as_deref().unwrap_or("<real>")
            );
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m\x1b[1;37m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K", fit(&l1, inner));
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m\x1b[90m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K", fit(&l2, inner));
        } else {
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K", " ".repeat(inner));
            let _ = writeln!(buf, "\x1b[36m│\x1b[0m{}\x1b[36m│\x1b[0m\x1b[K", " ".repeat(inner));
        }

        // 11-12. Toast bar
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

        // 13-14. Row hint + Bottom border
        let hint = " Row Keys: [↑/↓] Move  [Space] Toggle ON/OFF  [Enter] Edit  [r] New Random  [s] Save Defaults  [q] Quit";
        let _ = writeln!(
            buf,
            "\x1b[36m│\x1b[0m\x1b[7m{}\x1b[0m\x1b[36m│\x1b[0m\x1b[K",
            fit(hint, inner)
        );
        let _ = write!(buf, "\x1b[36m╰{}╯\x1b[0m\x1b[J", "─".repeat(inner));

        // Centered Edit Modal overlay
        if let Some(modal) = &self.edit {
            let mw = cols.saturating_sub(10).clamp(44, 72);
            let mi = mw - 2;
            let top = rows / 2 - 3;
            let left = (cols.saturating_sub(mw)) / 2 + 1;
            let title = format!(" Edit {} (clear to revert to real ID) ", modal.key);
            let input_shown = format!(" > {}_", modal.buf);
            let err_line = modal
                .err
                .as_deref()
                .map(|e| format!(" ✗ {e}"))
                .unwrap_or_else(|| " [Enter] Save & Apply   [Esc] Cancel".into());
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
        32 => Ok(Key::Space),
        127 | 8 => Ok(Key::Backspace),
        27 => {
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
        ch if (0x21..=0x7e).contains(&ch) => Ok(Key::Char(ch as char)),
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

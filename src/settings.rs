//! User settings, stored as JSON in %LOCALAPPDATA%\HDRSnap.

use crate::annotate::Tool;
use crate::geom::RectI;
use crate::winutil::*;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::*;
use windows::core::GUID;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Highlights {
    /// Whites stay as bright as possible, little highlight detail.
    Crisp,
    Balanced,
    /// Most highlight detail, whites turn slightly grey next to HDR content.
    Detail,
}

impl Highlights {
    pub fn knee(self) -> f32 {
        match self {
            Highlights::Crisp => 0.92,
            Highlights::Balanced => 0.75,
            Highlights::Detail => 0.5,
        }
    }
}

/// When the selection shows the enlarged pixels next to the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Magnifier {
    Always,
    /// Only while Ctrl is held.
    WithCtrl,
    Never,
}

/// What the Snipping Tool registry value was before HDRSnap changed it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backup {
    #[default]
    Untouched,
    /// The value did not exist, which is normal on Windows 11.
    Missing,
    Value(u32),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub folder: PathBuf,
    pub auto_save: bool,
    pub auto_copy: bool,
    pub show_preview: bool,
    pub preview_secs: u32,
    pub highlights: Highlights,
    pub gif_fps: u32,
    pub gif_max_secs: u32,
    pub gif_countdown: u32,
    pub gif_cursor: bool,
    pub magnifier: Magnifier,
    /// Editor tools the user switched off. Kept as the ones to hide, so tools added later show up by themselves.
    pub hidden_tools: Vec<Tool>,
    /// Last choice in the editor, used for the next picture.
    pub text_outline: bool,
    pub use_print_screen: bool,
    pub last_area: Option<RectI>,
    /// Windows' own Print Screen setting before HDRSnap changed it. Outer None: not changed by us.
    /// Inner None: the value did not exist.
    pub snipping_backup: Backup,
    pub first_run_done: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            folder: known_folder(&FOLDERID_Pictures).unwrap_or_else(|| PathBuf::from("C:\\")).join("HDRSnap"),
            auto_save: true,
            auto_copy: true,
            show_preview: true,
            preview_secs: 6,
            highlights: Highlights::Balanced,
            gif_fps: 20,
            gif_max_secs: 60,
            gif_countdown: 3,
            gif_cursor: true,
            magnifier: Magnifier::Always,
            hidden_tools: vec![],
            text_outline: false,
            use_print_screen: true,
            last_area: None,
            snipping_backup: Backup::Untouched,
            first_run_done: false,
        }
    }
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

pub fn data_dir() -> PathBuf {
    // Lets the automated test run next to the real installation without touching its settings.
    if let Some(p) = std::env::var_os("HDRSNAP_DATA") {
        return p.into();
    }
    known_folder(&FOLDERID_LocalAppData).unwrap_or_else(std::env::temp_dir).join("HDRSnap")
}

impl Settings {
    fn file() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Settings {
        Self::load_from(&Self::file())
    }

    fn load_from(p: &Path) -> Settings {
        let mut s: Settings =
            std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        s.gif_fps = s.gif_fps.clamp(5, 50);
        s.gif_max_secs = s.gif_max_secs.clamp(5, 300);
        s.gif_countdown = s.gif_countdown.min(10);
        s.preview_secs = s.preview_secs.clamp(2, 60);
        s
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::file())
    }

    fn save_to(&self, p: &Path) -> Result<()> {
        std::fs::create_dir_all(p.parent().context("no folder")?)?;
        // Write next to the old file and swap, so a crash never leaves half a file.
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    /// Selecting always stays: the editor returns to it by itself, and it can do no harm to the picture.
    pub fn shows_tool(&self, t: Tool) -> bool {
        t == Tool::Select || !self.hidden_tools.contains(&t)
    }

    pub fn show_tool(&mut self, t: Tool, on: bool) {
        self.hidden_tools.retain(|h| *h != t);
        if !on && t != Tool::Select {
            self.hidden_tools.push(t);
        }
    }

    /// A free file name in the save folder, which is created when missing.
    pub fn new_file(&self, ext: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.folder)
            .with_context(|| format!("could not create {}", self.folder.display()))?;
        let base = format!("HDRSnap_{}", timestamp());
        Ok(free_name(&self.folder, &base, ext))
    }
}

/// For GIFs that only exist to be pasted. The clipboard refers to the file, so it has to stay for a while.
pub fn temp_file(ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("HDRSnap");
    let _ = std::fs::create_dir_all(&dir);
    free_name(&dir, &format!("HDRSnap_{}", timestamp()), ext)
}

/// Deletes HDRSnap's own temporary files once they are older than two days.
pub fn clean_temp() {
    let old = std::time::Duration::from_secs(2 * 86_400);
    for e in std::fs::read_dir(std::env::temp_dir().join("HDRSnap")).into_iter().flatten().flatten() {
        let ours = e.file_name().to_string_lossy().starts_with("HDRSnap_");
        let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if ours && age.is_some_and(|a| a > old) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A name that is not in use. Names given out earlier count as used, because their files may still be on the
/// way: two quick screenshots must not end up in the same file.
pub fn free_name(dir: &Path, base: &str, ext: &str) -> PathBuf {
    static GIVEN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let mut given = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    let mut p = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while p.exists() || given.contains(&p) {
        p = dir.join(format!("{base}_{n}.{ext}"));
        n += 1;
    }
    given.insert(p.clone());
    p
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const KEYBOARD_KEY: &str = "Control Panel\\Keyboard";
const SNIPPING: &str = "PrintScreenKeyForSnippingEnabled";

pub fn set_autostart(on: bool) -> Result<()> {
    if on {
        reg_set_string(RUN_KEY, "HDRSnap", &format!("\"{}\" --background", exe_path().display()))?;
    } else {
        reg_delete(RUN_KEY, "HDRSnap")?;
    }
    Ok(())
}

pub fn autostart() -> bool {
    use windows::Win32::System::Registry::*;
    use windows::core::PCWSTR;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(RUN_KEY).as_ptr()),
            PCWSTR(wide("HDRSnap").as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
        .is_ok()
    }
}

pub fn snipping_disabled() -> bool {
    reg_get_dword(KEYBOARD_KEY, SNIPPING) == Some(0)
}

/// Turns Windows' own "Print Screen opens Snipping Tool" off, or puts back what was there before.
pub fn set_snipping_disabled(s: &mut Settings, off: bool) -> Result<()> {
    if off {
        if s.snipping_backup == Backup::Untouched {
            s.snipping_backup = reg_get_dword(KEYBOARD_KEY, SNIPPING).map_or(Backup::Missing, Backup::Value);
            // Remember the old value before touching it.
            s.save()?;
        }
        reg_set_dword(KEYBOARD_KEY, SNIPPING, 0)?;
    } else {
        match s.snipping_backup {
            Backup::Value(v) if v != 0 => reg_set_dword(KEYBOARD_KEY, SNIPPING, v)?,
            _ => reg_delete(KEYBOARD_KEY, SNIPPING)?,
        }
        s.snipping_backup = Backup::Untouched;
        s.save()?;
    }
    broadcast_setting_change();
    Ok(())
}

/// Removes everything HDRSnap wrote to the registry. Pictures and settings stay.
pub fn uninstall() -> Result<()> {
    let mut s = Settings::load();
    if s.snipping_backup != Backup::Untouched {
        set_snipping_disabled(&mut s, false)?;
    }
    set_autostart(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_screenshots_get_different_names() {
        let dir = std::env::temp_dir().join("hdrsnap_names_test");
        // Nothing is written in between, just like when both files are still being saved.
        let names: BTreeSet<_> = (0..5).map(|_| free_name(&dir, "HDRSnap_x", "png")).collect();
        assert_eq!(names.len(), 5);
        assert!(names.contains(&dir.join("HDRSnap_x.png")) && names.contains(&dir.join("HDRSnap_x_5.png")));
    }

    #[test]
    fn saves_loads_and_survives_damage() {
        let dir = std::env::temp_dir().join(format!("hdrsnap_settings_{}", std::process::id()));
        let p = dir.join("settings.json");
        let s = Settings { gif_fps: 33, snipping_backup: Backup::Missing, last_area: Some(RectI::new(-5, 0, 10, 20)), magnifier: Magnifier::WithCtrl, hidden_tools: vec![Tool::Blur, Tool::Crop], ..Default::default() };
        s.save_to(&p).unwrap();
        // Everything has to survive, above all the backup of the Windows setting that uninstalling needs.
        assert_eq!(Settings::load_from(&p), s);
        let s = Settings { snipping_backup: Backup::Value(1), ..s };
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p), s);
        std::fs::write(&p, b"{ broken").unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
        std::fs::write(&p, br#"{"gif_fps": 9000}"#).unwrap();
        assert_eq!(Settings::load_from(&p).gif_fps, 50);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tools_can_be_hidden_except_select() {
        let mut s = Settings::default();
        assert!(s.shows_tool(Tool::Blur));
        s.show_tool(Tool::Blur, false);
        s.show_tool(Tool::Blur, false);
        s.show_tool(Tool::Select, false);
        assert_eq!(s.hidden_tools, [Tool::Blur]);
        assert!(!s.shows_tool(Tool::Blur) && s.shows_tool(Tool::Arrow) && s.shows_tool(Tool::Select));
        s.show_tool(Tool::Blur, true);
        assert_eq!(s, Settings::default());
        // Not even a file changed by hand takes it away.
        s.hidden_tools = vec![Tool::Select];
        assert!(s.shows_tool(Tool::Select));
    }

    #[test]
    fn free_name_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("hdrsnap_names_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = free_name(&dir, "x", "png");
        std::fs::write(&a, b"").unwrap();
        assert_eq!(free_name(&dir, "x", "png"), dir.join("x_2.png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

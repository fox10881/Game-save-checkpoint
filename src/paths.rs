//! Common system paths and glob helpers.
//!
//! Adapted from Ludusavi's `src/path.rs` (`CommonPath` and the
//! "globbable" path handling in `StrictPath`).

use std::sync::LazyLock;

/// Well-known system folders used to expand manifest placeholders.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub enum CommonPath {
    Config,
    Data,
    DataLocal,
    DataLocalLow,
    Document,
    Home,
    Public,
    SavedGames,
    WindowsProgramData,
    WindowsSystemRoot,
}

fn check_dir(path: Option<std::path::PathBuf>) -> Option<String> {
    Some(normalize(&path?.to_string_lossy()))
}

static CONFIG: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::config_dir()));
static DATA: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::data_dir()));
static DATA_LOCAL: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::data_local_dir()));
static DATA_LOCAL_LOW: LazyLock<Option<String>> =
    LazyLock::new(|| check_dir(dirs::home_dir().map(|x| x.join("AppData").join("LocalLow"))));
static DOCUMENT: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::document_dir()));
static HOME: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::home_dir()));
static PUBLIC: LazyLock<Option<String>> = LazyLock::new(|| check_dir(dirs::public_dir()));
static SAVED_GAMES: LazyLock<Option<String>> =
    LazyLock::new(|| check_dir(dirs::home_dir().map(|x| x.join("Saved Games"))));
static WINDOWS_PROGRAM_DATA: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("ProgramData")
        .ok()
        .map(|x| normalize(&x))
        .or_else(|| Some("C:/ProgramData".to_string()))
});
static WINDOWS_SYSTEM_ROOT: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("windir")
        .ok()
        .map(|x| normalize(&x))
        .or_else(|| Some("C:/Windows".to_string()))
});

impl CommonPath {
    pub fn get(&self) -> Option<&'static str> {
        match self {
            Self::Config => CONFIG.as_deref(),
            Self::Data => DATA.as_deref(),
            Self::DataLocal => DATA_LOCAL.as_deref(),
            Self::DataLocalLow => DATA_LOCAL_LOW.as_deref(),
            Self::Document => DOCUMENT.as_deref(),
            Self::Home => HOME.as_deref(),
            Self::Public => PUBLIC.as_deref(),
            Self::SavedGames => SAVED_GAMES.as_deref(),
            Self::WindowsProgramData => WINDOWS_PROGRAM_DATA.as_deref(),
            Self::WindowsSystemRoot => WINDOWS_SYSTEM_ROOT.as_deref(),
        }
    }
}

/// The OS user name, used for the `<osUserName>` placeholder.
pub static OS_USERNAME: LazyLock<String> = LazyLock::new(|| {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "*".to_string())
});

/// Normalize a path: forward slashes, no trailing slash, no `\\?\` prefix.
pub fn normalize(path: &str) -> String {
    let mut p = path.trim().replace('\\', "/");
    if let Some(stripped) = p.strip_prefix("//?/") {
        p = stripped.to_string();
    }
    while p.len() > 3 && p.ends_with('/') {
        p.pop();
    }
    p
}

/// Escape glob metacharacters in a literal path so it can be embedded
/// in a glob pattern (equivalent of `globset::escape` in Ludusavi).
pub fn escape_glob(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '[' => out.push_str("[[]"),
            ']' => out.push_str("[]]"),
            '*' => out.push_str("[*]"),
            '?' => out.push_str("[?]"),
            _ => out.push(ch),
        }
    }
    out
}

/// Split a normalized absolute path into (drive, remainder), like
/// Ludusavi's `StrictPath::split_drive`. `C:/Users/foo` -> (`C:`, `Users/foo`).
pub fn split_drive(path: &str) -> (String, String) {
    let normalized = normalize(path);
    if let Some(rest) = normalized.strip_prefix("//") {
        // UNC path: \\server\share\...
        return (format!("\\\\{}", rest.split('/').next().unwrap_or("")), {
            let mut parts = rest.splitn(2, '/');
            parts.next();
            parts.next().unwrap_or("").to_string()
        });
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let drive = normalized[..2].to_uppercase();
        let rest = normalized[2..].trim_start_matches('/').to_string();
        (drive, rest)
    } else {
        (String::new(), normalized.trim_start_matches('/').to_string())
    }
}

/// Render bytes as a human-readable size.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// The directory the executable lives in — the anchor for every
/// portable-relative path (`config.yaml`, `debug.log`, and a `backups/`
/// entry in the config). Falls back to the process CWD if the exe
/// path can't be resolved.
pub fn exe_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Resolve `path` portably: absolute paths pass through untouched;
/// relative paths anchor to the exe dir, NOT the process CWD — so a
/// `backups/` entry in `config.yaml` means "next to the .exe" even
/// when the app is launched from another directory or a shortcut.
pub fn resolve_portable(path: &str) -> std::path::PathBuf {
    let p = std::path::PathBuf::from(path);
    if p.is_absolute() {
        p
    } else {
        exe_dir().join(p)
    }
}

/// Legacy user-profile aliases for Windows known folders, built once
/// at first use. Restore uses them to rewrite a recorded save path to
/// the folder's CURRENT location — the classic OneDrive "folder
/// backup" hijack, where `Documents` really means
/// `OneDrive\Documents` to any app going through the known-folder
/// API. Sorted longest-prefix-first so `AppData/Local/Low` wins over
/// `AppData/Local`.
static RESTORE_REDIRECTS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    let Some(home) = CommonPath::Home.get() else {
        return vec![];
    };
    let home = normalize(&home);
    let to_s =
        |p: Option<std::path::PathBuf>| p.map(|p| normalize(&p.to_string_lossy()));
    let mut rules: Vec<(String, String)> = vec![];
    let mut add = |aliases: &[&str], target: Option<String>| {
        let Some(t) = target else { return };
        for a in aliases {
            rules.push((format!("{home}/{a}"), t.clone()));
        }
    };
    add(
        &["Documents", "My Documents"],
        CommonPath::Document.get().map(|s| s.to_string()),
    );
    add(
        &["Saved Games"],
        CommonPath::SavedGames.get().map(|s| s.to_string()),
    );
    add(
        &[
            "AppData/Local/Low",
            "AppData/LocalLow",
            "Local Settings/Application Data/Low",
        ],
        CommonPath::DataLocalLow.get().map(|s| s.to_string()),
    );
    add(
        &["AppData/Local", "Local Settings/Application Data"],
        CommonPath::DataLocal.get().map(|s| s.to_string()),
    );
    add(
        &["AppData/Roaming", "Application Data"],
        CommonPath::Data.get().map(|s| s.to_string()),
    );
    add(&["Desktop"], to_s(dirs::desktop_dir()));
    add(&["Music", "My Music"], to_s(dirs::audio_dir()));
    add(&["Pictures", "My Pictures"], to_s(dirs::picture_dir()));
    add(&["Videos", "My Videos"], to_s(dirs::video_dir()));
    rules.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    rules
});

/// Rewrite a recorded save path to its CURRENT known-folder location:
/// `C:/Users/x/Documents/foo` -> `C:/Users/x/OneDrive/Documents/foo`
/// when Documents is OneDrive-redirected. No-op when the folder never
/// moved (the alias already resolves to itself) or the path isn't
/// under the user's home. Matching is case-insensitive; the tail is
/// preserved verbatim. Applying this to BOTH sides of any path
/// comparison puts them in the same canonical space, so a file
/// restored to OneDrive still hash-matches a `~/Documents` mapping
/// key.
pub fn redirect_restore_target(path: &str) -> String {
    let norm = normalize(path);
    let lower = norm.to_lowercase();
    for (prefix, target) in RESTORE_REDIRECTS.iter() {
        let p = prefix.to_lowercase();
        if lower == p {
            return target.clone();
        }
        let p_slash = format!("{p}/");
        if lower.starts_with(&p_slash) {
            let tail = &norm[p_slash.len()..];
            let rewritten = format!("{target}/{tail}");
            return if rewritten == norm { norm } else { rewritten };
        }
    }
    norm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_maps_home_documents_to_current_known_folder() {
        let home = normalize(&CommonPath::Home.get().unwrap());
        let doc = normalize(&CommonPath::Document.get().unwrap());
        let out = redirect_restore_target(&format!("{home}/Documents/Game/save.sav"));
        assert_eq!(out, format!("{doc}/Game/save.sav"));
    }

    #[test]
    fn redirect_handles_legacy_my_documents_alias() {
        let home = normalize(&CommonPath::Home.get().unwrap());
        let doc = normalize(&CommonPath::Document.get().unwrap());
        let out = redirect_restore_target(&format!("{home}/My Documents/save.sav"));
        assert_eq!(out, format!("{doc}/save.sav"));
    }

    #[test]
    fn redirect_leaves_unredirected_appdata_alone() {
        // AppData/Roaming resolves to itself on every normal machine —
        // the rewrite must be a no-op when the folder never moved.
        let home = normalize(&CommonPath::Home.get().unwrap());
        let roaming = normalize(&CommonPath::Data.get().unwrap());
        let input = format!("{home}/AppData/Roaming/Game/save.sav");
        assert_eq!(
            redirect_restore_target(&input),
            format!("{roaming}/Game/save.sav")
        );
    }

    #[test]
    fn redirect_leaves_paths_outside_home_alone() {
        let input = "D:/SteamLibrary/saves/game/save.sav";
        assert_eq!(redirect_restore_target(input), input);
    }

    #[test]
    fn redirect_is_case_insensitive_on_prefix() {
        let home = normalize(&CommonPath::Home.get().unwrap());
        let doc = normalize(&CommonPath::Document.get().unwrap());
        let out = redirect_restore_target(&format!("{home}/documents/Game/save.sav"));
        assert_eq!(out, format!("{doc}/Game/save.sav"));
    }
}

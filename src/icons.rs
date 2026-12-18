//! Game image extraction.
//!
//! Primary source: the Steam CDN store header for the game's appid
//! (`steam.id` from Ludusavi's `manifest.yaml`), downloaded once and
//! cached under `cache/images/`.
//!
//! Fallback: locate the game's executable inside its install directory
//! and pull the embedded icon out of the PE resources — `pelite`
//! reassembles the RT_GROUP_ICON into a standard `.ico` file and the
//! `ico` crate decodes it.
//!
//! Pure Rust — no Win32 calls — so it compiles and is testable
//! everywhere.

use std::io::Read;
use std::path::{Path, PathBuf};

use egui::ColorImage;

/// Stems that mark an executable as a helper, never the game itself.
const IGNORED_STEMS: &[&str] = &[
    "unins", "uninst", "setup", "install", "vcredist", "dxsetup", "crash", "report", "updat",
    "patch", "redist", "dotnet", "helper", "service", "eac", "anticheat", "dumper",
];

fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn collect_exes(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
            out.push(p);
        } else if depth > 0 && p.is_dir() {
            collect_exes(&p, depth - 1, out);
        }
    }
}

/// Pick the most likely game exe inside `dir`. Searches the top level
/// plus two levels of subdirectories (covers `Binaries/Win64`-style
/// layouts), drops known helper executables, then prefers an exe
/// named after the install dir or the game, then the biggest file.
pub fn find_exe(dir: &Path, game_name: &str) -> Option<PathBuf> {
    let mut exes = Vec::new();
    collect_exes(dir, 2, &mut exes);
    exes.retain(|p| {
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        !IGNORED_STEMS.iter().any(|bad| stem.contains(bad))
    });
    if exes.is_empty() {
        return None;
    }

    let dir_key = normalized(&dir.file_name()?.to_string_lossy());
    let game_key = normalized(game_name);
    let mut scored: Vec<_> = exes
        .into_iter()
        .map(|p| {
            let stem = normalized(&p.file_stem().unwrap_or_default().to_string_lossy());
            // Name affinity: "palworld" dir vs "Palworld-Win64-Shipping" exe.
            let name_match = !stem.is_empty()
                && ((!dir_key.is_empty() && stem.contains(&dir_key))
                    || (!game_key.is_empty() && stem.contains(&game_key)));
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            (name_match, size, p)
        })
        .collect();
    // Best first: name match, then largest exe.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    Some(scored.remove(0).2)
}

/// Extract the largest icon embedded in `exe` as RGBA pixels.
pub fn extract_icon(exe: &Path) -> Option<ColorImage> {
    let data = std::fs::read(exe).ok()?;
    let pe = pelite::PeFile::from_bytes(&data).ok()?;
    let resources = pe.resources().ok()?;

    let mut best: Option<(u32, ColorImage)> = None;
    for (_name, group) in resources.icons().filter_map(Result::ok) {
        // Reassemble the group into a standard .ico file, then decode.
        let mut ico_buf = Vec::new();
        if group.write(&mut ico_buf).is_err() {
            continue;
        }
        let Ok(dir) = ico::IconDir::read(std::io::Cursor::new(&ico_buf)) else {
            continue;
        };
        for entry in dir.entries() {
            let Ok(img) = entry.decode() else {
                continue;
            };
            let (w, h) = (img.width(), img.height());
            let score = w.max(h);
            if best.as_ref().is_none_or(|(s, _)| score > *s) {
                let rgba = img.rgba_data();
                if rgba.len() == (w as usize) * (h as usize) * 4 {
                    best = Some((
                        score,
                        ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba),
                    ));
                }
            }
        }
    }
    best.map(|(_, img)| img)
}

/// Locate + extract in one step. `hint` is the directory most likely to
/// hold the exe — the Steam install dir when known, else a save dir.
pub fn icon_for_game(game_name: &str, hint_dir: &str) -> Option<ColorImage> {
    if hint_dir.is_empty() {
        return None;
    }
    let dir = PathBuf::from(hint_dir);
    if !dir.is_dir() {
        return None;
    }
    let exe = find_exe(&dir, game_name)?;
    extract_icon(&exe)
}

/// Steam CDN store-header URL for an appid — no API key needed.
fn steam_header_url(app_id: u32) -> String {
    format!(
        "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{app_id}/header.jpg"
    )
}

/// Where a Steam header is kept between runs.
fn steam_cache_path(cache_dir: &Path, app_id: u32) -> PathBuf {
    cache_dir.join("images").join(format!("{app_id}.jpg"))
}

/// Download-and-cache image primitive shared by both URL schemes:
/// disk hit first, otherwise one capped GET written back to the cache.
fn image_from_url_or_cache(url: &str, disk: &Path) -> Option<ColorImage> {
    let bytes = if disk.is_file() {
        std::fs::read(disk).ok()?
    } else {
        let response = ureq::get(url)
            .timeout(std::time::Duration::from_secs(8))
            .call()
            .ok()?;
        let mut buf = Vec::new();
        // Headers are ~50-150KB; cap the read so a bad endpoint can't
        // stream forever.
        response
            .into_reader()
            .take(2 * 1024 * 1024)
            .read_to_end(&mut buf)
            .ok()?;
        if let Some(dir) = disk.parent()
            && std::fs::create_dir_all(dir).is_ok()
        {
            std::fs::write(&disk, &buf).ok();
        }
        buf
    };
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    Some(ColorImage::from_rgba_unmultiplied([w, h], img.as_raw()))
}

/// The wide Steam header image (460x215) for `app_id` via the classic
/// unversioned CDN path — which still works for older games, and (the
/// important part) reads the disk cache regardless of which scheme the
/// bytes originally came through.
fn steam_header(app_id: u32, cache_dir: &Path) -> Option<ColorImage> {
    image_from_url_or_cache(&steam_header_url(app_id), &steam_cache_path(cache_dir, app_id))
}

/// One cached name→image resolution. Steam moved to hash-versioned
/// asset URLs in their CDN (`apps/<id>/<hash>/header.jpg`), so the
/// appid alone is no longer enough — the exact header URL must be
/// remembered too. `id == 0` or an empty `url` are negative cache:
/// non-Steam games and header-less entries cost one lookup ever, not
/// one per launch.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CachedImage {
    id: u32,
    #[serde(default)]
    url: String,
}

/// Name-based image-resolution cache — custom games and manifest
/// stubs carry no `steam.id`, so both the appid AND its hash-versioned
/// header URL come from the store's own APIs, kept on disk forever.
fn appid_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("images").join("appids.yaml")
}

fn load_appid_cache(cache_dir: &Path) -> std::collections::BTreeMap<String, CachedImage> {
    let path = appid_cache_path(cache_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return std::collections::BTreeMap::new();
    };
    serde_yaml::from_str(&text).unwrap_or_default()
}

fn save_appid_cache(cache_dir: &Path, map: &std::collections::BTreeMap<String, CachedImage>) {
    let path = appid_cache_path(cache_dir);
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_ok()
        && let Ok(text) = serde_yaml::to_string(map)
    {
        std::fs::write(&path, text).ok();
    }
}

/// Alphanumeric-only lowercase comparison key — store pages decorate
/// names with ™/® and punctuation users never type.
fn name_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Pick the appid out of a storesearch response: exact normalized name
/// match first (skips DLC/soundtrack noise), otherwise the first `app`
/// item at all. Pure — unit-tested with canned payloads.
fn pick_appid(json: &ureq::serde_json::Value, query: &str) -> Option<u32> {
    let items = json.get("items")?.as_array()?;
    let want = name_key(query);
    let mut first_app: Option<u32> = None;
    for item in items {
        if item.get("type").and_then(|t| t.as_str()) != Some("app") {
            continue;
        }
        let id = item.get("id").and_then(|i| i.as_u64()).map(|i| i as u32);
        let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if let (Some(id), true) = (id, name_key(name) == want) {
            return Some(id);
        }
        if first_app.is_none() {
            first_app = id;
        }
    }
    first_app
}

/// The storesearch endpoint — same one the store website itself uses.
fn search_appid_by_name(name: &str) -> Option<u32> {
    ureq::get("https://store.steampowered.com/api/storesearch/")
        .query("term", name)
        .query("cc", "US")
        .query("l", "english")
        .timeout(std::time::Duration::from_secs(8))
        .call()
        .ok()
        .and_then(|r| r.into_json::<ureq::serde_json::Value>().ok())
        .and_then(|json| pick_appid(&json, name))
}

/// appdetails → `header_image`: the hash-versioned 460x215 URL. Under
/// Steam's current CDN each asset carries its own hash, so this is the
/// ONLY reliable way to reach header.jpg for newer games — the classic
/// unversioned path 404s for them (verified: Resident Evil Requiem,
/// Phantom Blade Zero). The `?t=` cache-buster is stripped; the plain
/// URL serves fine without it.
fn fetch_header_image_url(app_id: u32) -> Option<String> {
    let url = format!("https://store.steampowered.com/api/appdetails?appids={app_id}&filters=basic");
    let json = ureq::get(&url)
        .timeout(std::time::Duration::from_secs(8))
        .call()
        .ok()?
        .into_json::<ureq::serde_json::Value>()
        .ok()?;
    let raw = json
        .get(app_id.to_string())?
        .get("data")?
        .get("header_image")?
        .as_str()?;
    Some(raw.split('?').next().unwrap_or(raw).to_string())
}

/// Resolve a game to `(appid, hash-versioned header URL)` — disk cache
/// first, otherwise the API chain: storesearch for the appid when the
/// manifest didn't provide one, then appdetails for the real image
/// URL. Negative results are cached too (id 0 / empty url), so a game
/// with no Steam presence costs exactly two failed requests forever.
fn resolve_image_url(
    name: &str,
    steam_id: Option<u32>,
    cache_dir: &Path,
) -> Option<(u32, String)> {
    let key = name_key(name);
    if key.is_empty() {
        return None;
    }
    let mut cache = load_appid_cache(cache_dir);
    if let Some(cached) = cache.get(&key) {
        return if cached.id != 0 && !cached.url.is_empty() {
            Some((cached.id, cached.url.clone()))
        } else {
            None
        };
    }

    let id = steam_id.or_else(|| search_appid_by_name(name));
    let entry = match id {
        Some(id) => {
            let url = fetch_header_image_url(id).unwrap_or_default();
            CachedImage { id, url }
        }
        None => CachedImage {
            id: 0,
            url: String::new(),
        },
    };
    let resolved = (entry.id != 0 && !entry.url.is_empty()).then(|| (entry.id, entry.url.clone()));
    cache.insert(key, entry);
    save_appid_cache(cache_dir, &cache);
    resolved
}

/// Where a user-picked image lives: one PNG per game, keyed by the
/// normalized name so it never depends on Steam at all. Always a real
/// PNG — the picker re-encodes whatever format the user chose.
fn custom_image_path(cache_dir: &Path, game_name: &str) -> PathBuf {
    cache_dir
        .join("images")
        .join("custom")
        .join(format!("{}.png", name_key(game_name)))
}

pub fn has_custom_image(cache_dir: &Path, game_name: &str) -> bool {
    custom_image_path(cache_dir, game_name).is_file()
}

/// The user-override entry point of the fallback chain: decode,
/// downscale anything wider than the Steam header width (keeps the
/// cache small — a 4K screenshot would otherwise sit there at tens of
/// MB), re-encode as PNG. Any decode failure is reported so the UI can
/// say why the file was rejected.
pub fn set_custom_image(
    cache_dir: &Path,
    game_name: &str,
    source: &Path,
) -> Result<(), String> {
    let img = image::load_from_memory(&std::fs::read(source).map_err(|e| e.to_string())?)
        .map_err(|e| format!("not a readable image: {e}"))?;
    let img = if img.width() > 460 {
        let h = (460u64 * img.height() as u64 / img.width() as u64).max(1) as u32;
        image::DynamicImage::ImageRgba8(image::imageops::resize(
            &img,
            460,
            h,
            image::imageops::FilterType::Lanczos3,
        ))
    } else {
        img
    };
    let dest = custom_image_path(cache_dir, game_name);
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    std::fs::write(&dest, buf.into_inner()).map_err(|e| e.to_string())
}

/// Drop the override so the automatic chain (Steam/exe) takes over
/// again. Returns whether a file was actually there.
pub fn remove_custom_image(cache_dir: &Path, game_name: &str) -> bool {
    let path = custom_image_path(cache_dir, game_name);
    path.is_file() && std::fs::remove_file(path).is_ok()
}

fn read_custom_image(cache_dir: &Path, game_name: &str) -> Option<ColorImage> {
    let bytes = std::fs::read(custom_image_path(cache_dir, game_name)).ok()?;
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    Some(ColorImage::from_rgba_unmultiplied([w, h], img.as_raw()))
}

/// Full fallback chain for the card image: the user's own override
/// first (explicit choice beats every automatic source), then the
/// classic CDN header (which also reads every disk-cached file
/// regardless of origin scheme), then the storesearch+appdetails
/// resolution for hash-versioned assets, else the embedded exe icon.
pub fn fetch_game_image(
    game_name: &str,
    steam_id: Option<u32>,
    hint_dir: &str,
    cache_dir: &Path,
) -> Option<ColorImage> {
    if let Some(img) = read_custom_image(cache_dir, game_name) {
        return Some(img);
    }
    if let Some(id) = steam_id
        && let Some(img) = steam_header(id, cache_dir)
    {
        return Some(img);
    }
    // Reached when there's no manifest appid (custom games, stubs) OR
    // the classic unversioned path 404s — Steam's hash-versioned CDN
    // scheme broke the old URL for newer titles either way.
    if let Some((id, url)) = resolve_image_url(game_name, steam_id, cache_dir)
        && let Some(img) = image_from_url_or_cache(&url, &steam_cache_path(cache_dir, id))
    {
        return Some(img);
    }
    icon_for_game(game_name, hint_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_appid_prefers_exact_match_over_dlc() {
        // Canned storesearch payload shaped like the real one: the game
        // itself first, then DLC noise — plus a trademark-decorated
        // exact match further down.
        let json = ureq::serde_json::json!({
            "total": 3,
            "items": [
                {"type": "app", "name": "Some Other Game - Deluxe Kit", "id": 111},
                {"type": "app", "name": "Resident Evil™ Requiem", "id": 3764200},
                {"type": "dlc", "name": "Resident Evil Requiem - Deluxe Kit", "id": 3990820},
            ]
        });
        // Exact (normalized) match wins even though it's not first.
        assert_eq!(pick_appid(&json, "Resident Evil Requiem"), Some(3764200));
    }

    #[test]
    fn pick_appid_falls_back_to_first_app() {
        let json = ureq::serde_json::json!({
            "items": [
                {"type": "video", "name": "Trailer", "id": 1},
                {"type": "app", "name": "Completely Different", "id": 42},
            ]
        });
        assert_eq!(pick_appid(&json, "nonexistent query"), Some(42));
        // No app items at all → nothing.
        let empty = ureq::serde_json::json!({"items": [{"type": "dlc", "name": "x", "id": 7}]});
        assert_eq!(pick_appid(&empty, "x"), None);
        let total_empty = ureq::serde_json::json!({"items": []});
        assert_eq!(pick_appid(&total_empty, "x"), None);
    }

    #[test]
    fn custom_image_roundtrip_and_priority() {
        let dir = std::env::temp_dir().join(format!("gsc_custom_img_{}", std::process::id()));
        let cache = dir.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        // A tiny valid PNG as the "user-picked" source.
        let src = dir.join("pick.png");
        let rgba = image::RgbaImage::from_pixel(8, 4, image::Rgba([200, 30, 30, 255]));
        rgba.save(&src).unwrap();

        assert!(!has_custom_image(&cache, "Some Game"));
        set_custom_image(&cache, "Some Game", &src).unwrap();
        assert!(has_custom_image(&cache, "Some Game"));
        // Priority: the override wins even when nothing else exists.
        let img = fetch_game_image("Some Game", None, "", &cache).expect("custom image");
        assert_eq!(img.width(), 8);
        assert_eq!(img.height(), 4);
        // Name-key normalization: punctuation/case irrelevant.
        assert!(has_custom_image(&cache, "some-game!"));
        assert!(remove_custom_image(&cache, "Some Game"));
        assert!(!has_custom_image(&cache, "Some Game"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_image_downscales_wide_sources() {
        let dir = std::env::temp_dir().join(format!("gsc_custom_wide_{}", std::process::id()));
        let cache = dir.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("wide.png");
        let rgba = image::RgbaImage::from_pixel(920, 430, image::Rgba([1, 2, 3, 255]));
        rgba.save(&src).unwrap();
        set_custom_image(&cache, "Wide", &src).unwrap();
        let img = fetch_game_image("Wide", None, "", &cache).expect("custom image");
        assert_eq!(img.width(), 460);
        assert_eq!(img.height(), 215);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_image_rejects_non_images() {
        let dir = std::env::temp_dir().join(format!("gsc_custom_bad_{}", std::process::id()));
        let cache = dir.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("notanimage.png");
        std::fs::write(&src, b"definitely not an image").unwrap();
        assert!(set_custom_image(&cache, "Bad", &src).is_err());
        assert!(!has_custom_image(&cache, "Bad"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appid_cache_negative_entries_mean_none() {
        let dir = std::env::temp_dir().join(format!("gsc_appids_{}", std::process::id()));
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            "notongsin".to_string(),
            CachedImage {
                id: 0,
                url: String::new(),
            },
        );
        map.insert(
            "realgame".to_string(),
            CachedImage {
                id: 123,
                url: "https://example/header.jpg".to_string(),
            },
        );
        save_appid_cache(&dir, &map);
        let loaded = load_appid_cache(&dir);
        assert_eq!(loaded.get("notongsin").map(|c| c.id), Some(0));
        assert_eq!(loaded.get("realgame").map(|c| c.id), Some(123));
        assert_eq!(
            loaded.get("realgame").map(|c| c.url.as_str()),
            Some("https://example/header.jpg")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn find_exe_prefers_matching_name_and_ignores_helpers() {
        let dir = std::env::temp_dir().join(format!("gsc_icon_{}", std::process::id()));
        let sub = dir.join("Binaries").join("Win64");
        std::fs::create_dir_all(&sub).unwrap();
        let helper = dir.join("uninstall.exe");
        let small = dir.join("util.exe");
        let game = sub.join("coolgame-win64-shipping.exe");
        std::fs::write(&helper, b"x").unwrap();
        std::fs::write(&small, b"xx").unwrap();
        std::fs::write(&game, b"xxx").unwrap();

        // Name affinity beats size.
        let found = find_exe(&dir, "CoolGame").unwrap();
        assert!(found.ends_with("coolgame-win64-shipping.exe"));
        // Helpers are excluded: rename the game exe away, util.exe wins.
        let moved = sub.join("coolgame2.exe");
        std::fs::rename(&game, &moved).unwrap();
        let found = find_exe(&dir, "zz-no-match").unwrap();
        assert!(found.ends_with("coolgame2.exe"), "largest exe wins");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn steam_header_serves_disk_cache() {
        // Write a PNG under the .jpg cache name — decoding sniffs the
        // magic bytes, so the extension is irrelevant. This proves the
        // cache path round-trips without any network.
        let dir = std::env::temp_dir().join(format!("gsc_steam_{}", std::process::id()));
        let app_id = 4_294_000_000u32;
        let path = steam_cache_path(&dir, app_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(4, 2, image::Rgba([7, 8, 9, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&path, &png).unwrap();

        let img = steam_header(app_id, &dir).expect("cached image should decode");
        assert_eq!(img.size, [4, 2]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn icon_for_game_returns_none_for_missing_dirs() {
        assert!(icon_for_game("Nope", "").is_none());
        assert!(icon_for_game("Nope", "Z:/definitely/missing/dir").is_none());
        // A real dir with no exe also yields nothing.
        let dir = std::env::temp_dir().join(format!("gsc_noexe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(icon_for_game("Nope", dir.to_str().unwrap()).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}

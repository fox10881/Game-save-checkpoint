//! Which Windows fonts cover the UI's symbol glyphs? Picks the minimal
//! fallback set after the system_fonts feature was dropped.
use ab_glyph::{Font, FontVec};

fn covers(path: &str, cps: &[char]) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return vec![];
    };
    let Ok(font) = FontVec::try_from_vec(bytes) else {
        return vec![];
    };
    cps.iter()
        .filter(|&&c| font.glyph_id(c).0 != 0)
        .map(|c| format!("U+{:04X} {}", *c as u32, c))
        .collect()
}

fn main() {
    let cps: Vec<char> = ['⚙', '✅', '❌', '✓', '→', '←', '•', '…', '—', '–', '·'].to_vec();
    let total = cps.len();
    for (name, path) in [
        ("seguisym", "C:/Windows/Fonts/seguisym.ttf"),
        ("segoeui", "C:/Windows/Fonts/segoeui.ttf"),
        ("seguiemj", "C:/Windows/Fonts/seguiemj.ttf"),
        ("arial", "C:/Windows/Fonts/arial.ttf"),
        ("tahoma", "C:/Windows/Fonts/tahoma.ttf"),
        ("tradbdo", "C:/Windows/Fonts/tradbdo.ttf"),
        ("arialuni", "C:/Windows/Fonts/arialuni.ttf"),
        ("DejaVuSans", "C:/Windows/Fonts/DejaVuSans.ttf"),
    ] {
        let hit = covers(path, &cps);
        println!("{name}: {}/{} covered -> {:?}", hit.len(), total, hit);
    }
    // Also probe what egui bundles can't be probed here; report file sizes for cost estimate.
    for (name, path) in [("seguisym", "C:/Windows/Fonts/seguisym.ttf"), ("seguiemj", "C:/Windows/Fonts/seguiemj.ttf")] {
        if let Ok(m) = std::fs::metadata(path) {
            println!("{name} file size: {} KB", m.len() / 1024);
        }
    }
}

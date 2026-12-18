//! Embed `assets/app-icon.ico` as the Windows executable icon.
//! No-op on other platforms.
//!
//! Also generates `gdrive_credentials.rs` in OUT_DIR: the OAuth client
//! ID/secret baked into release builds. Source: the gitignored
//! `gdrive-credentials.txt` (KEY=value lines) falling back to the
//! GDRIVE_CLIENT_ID / GDRIVE_CLIENT_SECRET env vars. A fresh clone has
//! neither — the constants come out empty, the cloud section simply
//! stays unconfigured, and the repository carries no secrets.
fn main() {
    #[cfg(target_os = "windows")]
    {
        embed_resource::compile("assets/app-icon.rc", embed_resource::NONE)
            .manifest_required()
            .unwrap();
        // Recompile when the icon or the .rc changes.
        println!("cargo:rerun-if-changed=assets/app-icon.rc");
        println!("cargo:rerun-if-changed=assets/app-icon.ico");
    }

    println!("cargo:rerun-if-changed=gdrive-credentials.txt");
    println!("cargo:rerun-if-env-changed=GDRIVE_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=GDRIVE_CLIENT_SECRET");
    let mut client_id = String::new();
    let mut client_secret = String::new();
    if let Ok(text) = std::fs::read_to_string("gdrive-credentials.txt") {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "CLIENT_ID" => client_id = v.trim().to_string(),
                    "CLIENT_SECRET" => client_secret = v.trim().to_string(),
                    _ => {}
                }
            }
        }
    }
    if client_id.is_empty() {
        client_id = std::env::var("GDRIVE_CLIENT_ID").unwrap_or_default();
    }
    if client_secret.is_empty() {
        client_secret = std::env::var("GDRIVE_CLIENT_SECRET").unwrap_or_default();
    }
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set for build scripts");
    let dest = std::path::Path::new(&out_dir).join("gdrive_credentials.rs");
    // `{:?}` renders a properly escaped Rust string literal.
    std::fs::write(
        dest,
        format!(
            "pub const DEFAULT_CLIENT_ID: &str = {client_id:?};\n\
             pub const DEFAULT_CLIENT_SECRET: &str = {client_secret:?};\n"
        ),
    )
    .expect("cannot write gdrive_credentials.rs");
}

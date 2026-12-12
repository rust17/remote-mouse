use std::path::{Path, PathBuf};
use std::{env, fs};

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let web_path = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
                out.push((web_path, path));
            }
        }
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir.ancestors().nth(3).expect("repo root");
    let dist_dir = repo_root.join("web-client/dist");
    let tray_icon = repo_root.join("server-rs/assets/tray_icon.png");
    println!("cargo:rerun-if-changed={}", dist_dir.display());
    println!("cargo:rerun-if-changed={}", tray_icon.display());

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
    }
    let mut code = String::from("pub static EMBEDDED_WEB_FILES: &[(&str, &[u8])] = &[\n");
    for (rel, full) in &files {
        println!("cargo:rerun-if-changed={}", full.display());
        code.push_str(&format!("    (\"{}\", include_bytes!(\"{}\")),\n", esc(rel), esc(&full.to_string_lossy())));
    }
    code.push_str(&format!("];\npub static TRAY_ICON_PNG: &[u8] = include_bytes!(\"{}\");\n", esc(&tray_icon.to_string_lossy())));
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("embedded_web.rs"), code).expect("write embedded_web.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for fw in ["CoreGraphics", "ApplicationServices", "CoreAudio", "CoreFoundation", "AppKit"] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
        println!("cargo:rustc-link-lib=objc");
    }
}

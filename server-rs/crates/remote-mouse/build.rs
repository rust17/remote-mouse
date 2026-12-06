use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let web_path = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((web_path, path));
            }
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("repo root");
    let dist_dir = repo_root.join("web-client").join("dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let out_file = out_dir.join("embedded_web.rs");

    println!("cargo:rerun-if-changed={}", dist_dir.display());
    println!(
        "cargo:rerun-if-changed={}",
        repo_root
            .join("server")
            .join("src")
            .join("server")
            .join("assets")
            .join("tray_icon.png")
            .display()
    );

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
    }

    let mut code = String::from("pub static EMBEDDED_WEB_FILES: &[(&str, &[u8])] = &[\n");
    for (rel, full) in &files {
        println!("cargo:rerun-if-changed={}", full.display());
        let escaped_full = full.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_rel = rel.replace('\\', "\\\\").replace('"', "\\\"");
        code.push_str(&format!(
            "    (\"{escaped_rel}\", include_bytes!(\"{escaped_full}\")),\n"
        ));
    }
    code.push_str("];\n");

    let tray_icon = repo_root
        .join("server")
        .join("src")
        .join("server")
        .join("assets")
        .join("tray_icon.png");
    let escaped_icon = tray_icon
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    code.push_str(&format!(
        "pub static TRAY_ICON_PNG: &[u8] = include_bytes!(\"{escaped_icon}\");\n"
    ));

    fs::write(&out_file, code).expect("write embedded_web.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=objc");
    }
}

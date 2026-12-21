//! Embed the browser renderer libraries at build time.
//!
//! The libraries are pinned in `assets/package.json` / `assets/package-lock.json`.
//! If the pinned versions are not installed under `assets/node_modules`, this script runs
//! `npm ci` (or `bun install`) to fetch them, then copies the distributable files
//! into `OUT_DIR/vendor` where `src/assets.rs` embeds them with `include_bytes!`.
//!
//! Set `BRIEFING_VENDOR_DIR=/some/dir` to embed pre-built files from a flat
//! directory instead (offline builds); it must contain every file listed below.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const FILES: &[(&str, &str)] = &[
    ("marked.umd.js", "marked/lib/marked.umd.js"),
    ("purify.min.js", "dompurify/dist/purify.min.js"),
    ("highlight.min.js", "@highlightjs/cdn-assets/highlight.min.js"),
    ("pele.global.js", "pele/dist/pele.global.js"),
    ("vega.min.js", "vega/build/vega.min.js"),
    ("vega-lite.min.js", "vega-lite/build/vega-lite.min.js"),
    ("vega-embed.min.js", "vega-embed/build/vega-embed.min.js"),
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let assets_dir = manifest_dir.join("assets");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("vendor");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/package.json");
    println!("cargo:rerun-if-changed=assets/package-lock.json");
    println!("cargo:rerun-if-changed=assets/page.html");
    println!("cargo:rerun-if-changed=assets/dashboard.html");
    println!("cargo:rerun-if-changed=assets/demo.json");
    println!("cargo:rerun-if-env-changed=BRIEFING_VENDOR_DIR");

    // `briefing --version`: the release tag when the release build sets BRIEFING_VERSION,
    // otherwise the Cargo version marked as a dev build. Kept out of Cargo.toml so releases
    // need no version-bump commits.
    println!("cargo:rerun-if-env-changed=BRIEFING_VERSION");
    let version = env::var("BRIEFING_VERSION")
        .ok()
        .map(|v| v.trim().trim_start_matches('v').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{}-dev", env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION")));
    println!("cargo:rustc-env=BRIEFING_VERSION={version}");

    fs::create_dir_all(&out_dir).expect("create OUT_DIR/vendor");

    if let Some(dir) = env::var_os("BRIEFING_VENDOR_DIR") {
        let dir = PathBuf::from(dir);
        for (name, _) in FILES {
            copy(&dir.join(name), &out_dir.join(name));
        }
        return;
    }

    let node_modules = assets_dir.join("node_modules");
    if !assets_current(&assets_dir) {
        install(&assets_dir);
        assert!(assets_current(&assets_dir), "installed browser assets do not match assets/package.json");
    }
    for (name, rel) in FILES {
        copy(&node_modules.join(rel), &out_dir.join(name));
    }
}

// A lockfile update reruns this script, but the old dist files can still be present.
fn assets_current(assets: &Path) -> bool {
    let manifest: serde_json::Value = serde_json::from_slice(include_bytes!("assets/package.json")).unwrap();
    let modules = assets.join("node_modules");
    for (name, expected) in manifest["dependencies"].as_object().expect("pinned browser dependencies") {
        let path = modules.join(name).join("package.json");
        println!("cargo:rerun-if-changed={}", path.display());
        if !path.is_file() {
            return false;
        }
        let installed: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if installed["version"] != *expected {
            return false;
        }
    }
    FILES.iter().all(|(_, rel)| modules.join(rel).is_file())
}

fn copy(from: &Path, to: &Path) {
    println!("cargo:rerun-if-changed={}", from.display());
    if let Err(error) = fs::copy(from, to) {
        panic!("briefing: cannot embed {}: {error}", from.display());
    }
}

fn install(assets_dir: &Path) {
    println!("cargo:warning=briefing: installing pinned browser assets in {}", assets_dir.display());
    let attempts: [(&str, &[&str]); 2] = [
        ("npm", &["ci", "--ignore-scripts", "--no-audit", "--no-fund", "--loglevel=error"]),
        ("bun", &["install", "--frozen-lockfile", "--ignore-scripts", "--silent"]),
    ];
    let mut failures = Vec::new();
    for (program, args) in attempts {
        match Command::new(program).args(args).current_dir(assets_dir).status() {
            Ok(status) if status.success() => return,
            Ok(status) => failures.push(format!("{program}: exit {status}")),
            Err(error) => failures.push(format!("{program}: {error}")),
        }
    }
    panic!(
        "briefing: could not install browser assets into {} ({}). Install Node.js/npm or Bun, \
         or point BRIEFING_VENDOR_DIR at a directory containing: {}",
        assets_dir.display(),
        failures.join("; "),
        FILES.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
    );
}

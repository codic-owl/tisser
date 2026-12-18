//! Enumerate renderer-affecting files at compile time, including new modules
//! automatically. Unrelated server-only and scaffold code is not included.
use std::{fmt::Write, fs, path::Path};

fn add_tree(path: &Path, files: &mut Vec<String>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).expect("renderer source directory") {
            add_tree(&entry.expect("renderer source entry").path(), files);
        }
    } else if path
        .extension()
        .is_some_and(|ext| ext == "rs" || ext == "js")
    {
        files.push(path.to_str().expect("UTF-8 source path").replace('\\', "/"));
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.lock");
    let mut files = Vec::new();
    for path in [
        "src/build",
        "src/build.rs",
        "src/routing.rs",
        "src/metadata.rs",
        "src/images",
        "src/images.rs",
        "src/fonts.rs",
        "src/social.rs",
        "src/assets.rs",
        "src/htmx.rs",
        "src/prefetch.rs",
        "src/prefetch.js",
        "src/navigation.rs",
        "src/navigation.js",
        "src/deferred.rs",
        "src/deferred.js",
        "src/env.rs",
        "src/file_index.rs",
        "src/security.rs",
        "src/security/csp.rs",
        "src/guard.rs",
        "src/config.rs",
        "src/sitemap.rs",
        "src/sitemap",
    ] {
        if Path::new(path).exists() {
            add_tree(Path::new(path), &mut files);
        }
    }
    files.sort();
    files.dedup();
    let mut output = String::from("[\n");
    for file in files {
        writeln!(
            output,
            "include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/{file}\")).as_slice(),"
        )
        .unwrap();
    }
    output.push_str("]\n");
    fs::write(
        Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("renderer_sources.rs"),
        output,
    )
    .unwrap();
}

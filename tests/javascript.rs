#![cfg(feature = "javascript")]
use std::{fs, path::Path};
use tisser::build::{BuildMode, Builder};
fn write(root: &Path, name: &str, value: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}
const CONFIG: &str = r#"
[javascript]
enabled=true
[javascript.entries]
"scripts/main.js"="main.ts"
"scripts/other.js"="other.ts"
"#;
fn url(root: &Path, name: &str) -> String {
    let html = fs::read_to_string(root.join("dist").join(name)).unwrap();
    let start = html.find("/_next-rust/js/").unwrap();
    html[start..].split('"').next().unwrap().to_owned()
}
#[test]
fn native_graph_typescript_dynamic_chunks_and_incremental_public_values() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "next-rust.toml", CONFIG);
    write(p, ".env.public", "PUBLIC_GREETING=hello\nPUBLIC_UNUSED=one");
    write(p, ".env", "PRIVATE_SECRET=never-publish-me");
    write(
        p,
        "app/page.html",
        r#"<script type="module" src="/scripts/main.js"></script>"#,
    );
    write(
        p,
        "app/other/page.html",
        r#"<script type="module" src="/scripts/other.js"></script>"#,
    );
    write(
        p,
        "frontend/main.ts",
        r#"const greeting: string = import.meta.env.PUBLIC_GREETING; document.body.textContent = greeting; document.addEventListener("click",()=>import("./lazy").then(m => m.show()));"#,
    );
    write(
        p,
        "frontend/lazy.ts",
        r#"export function show(): void { document.body.textContent = "loaded-lazy"; }"#,
    );
    write(
        p,
        "frontend/other.ts",
        r#"document.body.textContent = "independent";"#,
    );
    write(p, "frontend/unreferenced.ts", "export const unused = 1;");
    let b = Builder::new(p);
    let first = b.build(BuildMode::Incremental).unwrap();
    assert!(first.javascript_compiled);
    let main = url(p, "index.html");
    let other = url(p, "other/index.html");
    let code = fs::read_to_string(p.join("dist").join(main.trim_start_matches('/'))).unwrap();
    assert!(
        code.contains("hello")
            && !code.contains("PUBLIC_GREETING")
            && !code.contains("loaded-lazy")
    );
    assert!(code.contains("import("));
    assert!(
        fs::read_to_string(p.join("dist/scripts/main.js"))
            .unwrap()
            .contains(&main)
    );
    assert!(!b.build(BuildMode::Incremental).unwrap().javascript_compiled);
    write(p, ".env.public", "PUBLIC_GREETING=hello\nPUBLIC_UNUSED=two");
    write(p, "frontend/unreferenced.ts", "export const unused = 2;");
    assert!(!b.build(BuildMode::Incremental).unwrap().javascript_compiled);
    write(
        p,
        "frontend/lazy.ts",
        r#"export function show(): void { document.body.textContent = "new-lazy"; }"#,
    );
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert!(changed.javascript_compiled);
    assert_eq!(changed.pages.built, 1);
    assert_ne!(url(p, "index.html"), main);
    assert_eq!(url(p, "other/index.html"), other);
    write(
        p,
        ".env.public",
        "PUBLIC_GREETING=goodbye\nPUBLIC_UNUSED=two",
    );
    let changed = b.build(BuildMode::Incremental).unwrap();
    assert_eq!(changed.pages.built, 1);
    let code = fs::read_to_string(
        p.join("dist")
            .join(url(p, "index.html").trim_start_matches('/')),
    )
    .unwrap();
    assert!(code.contains("goodbye") && !code.contains("never-publish-me"));
}
#[test]
fn browser_compiler_rejects_private_inputs_and_dynamic_env_access() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(p, "next-rust.toml", CONFIG);
    write(p, "app/page.html", "safe page");
    write(p, "frontend/main.ts", "document.body.textContent = 'safe';");
    write(p, "frontend/other.ts", "export const other = true;");
    write(p, ".env", "PRIVATE_SECRET=never-publish-me");
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    for source in [
        "document.body.textContent = import.meta.env.PRIVATE_SECRET;",
        "console.log(import.meta.env);",
        "console.log(import.meta.env['PUBLIC_MISSING']);",
        "import '../.env';",
    ] {
        write(p, "frontend/main.ts", source);
        let error = b.build(BuildMode::Incremental).unwrap_err();
        assert!(!format!("{error:#}").contains("never-publish-me"));
        assert_eq!(
            fs::read_to_string(p.join("dist/index.html")).unwrap(),
            "safe page"
        );
    }
}

#[test]
fn tsx_transformation_and_optional_source_maps() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "next-rust.toml",
        "[javascript]\nenabled=true\nsourcemaps=true\n[javascript.entries]\n'widget.js'='widget.tsx'",
    );
    write(
        p,
        "app/page.html",
        "<script type=\"module\" src=\"/widget.js\"></script>",
    );
    write(
        p,
        "frontend/widget.tsx",
        r#"const React = {createElement: (name: string, _: unknown, value: string) => name + value}; document.body.textContent = <span>widget</span>;"#,
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    let entry = url(p, "index.html");
    let code = fs::read_to_string(p.join("dist").join(entry.trim_start_matches('/'))).unwrap();
    assert!(!code.contains("<span>"));
    assert!(code.contains("widget"));
    let maps: Vec<_> = fs::read_dir(p.join("dist/_next-rust/js"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "map"))
        .collect();
    assert!(!maps.is_empty());
    let map: serde_json::Value =
        serde_json::from_slice(&fs::read(maps[0].path()).unwrap()).unwrap();
    assert!(map["sources"].is_array());
    assert!(
        map["sourcesContent"].is_null()
            || map["sourcesContent"]
                .as_array()
                .is_some_and(|a| a.iter().all(serde_json::Value::is_null))
    );
    assert!(!b.build(BuildMode::Incremental).unwrap().javascript_compiled);
}

#[test]
fn enabling_native_compiler_does_not_change_json_number_semantics() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "app/page.html",
        "{{ data.rows[0].amount * 2 }} / {{ data.rows[0].quantity + 1 }}",
    );
    write(
        p,
        "app/data.json",
        r#"{"rows":[{"amount":1.25,"quantity":4}]}"#,
    );
    let b = Builder::new(p);
    b.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        fs::read_to_string(p.join("dist/index.html")).unwrap(),
        "2.5 / 5"
    );
}

#[test]
fn explicitly_configured_text_and_file_loaders_track_assets() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    write(
        p,
        "tisser.toml",
        r#"
[javascript]
enabled=true
tree_shake=false
[javascript.entries]
"app.js"="main.ts"
[javascript.loaders]
txt="text"
svg="file"
"#,
    );
    write(
        p,
        "app/page.html",
        r#"<script type="module" src="/app.js"></script>"#,
    );
    write(
        p,
        "frontend/main.ts",
        "import message from './message.txt'; import logo from './logo.svg'; console.log(message,logo);",
    );
    write(p, "frontend/message.txt", "asset message one");
    write(
        p,
        "frontend/logo.svg",
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"></svg>"#,
    );
    let b = Builder::new(p);
    assert!(b.build(BuildMode::Incremental).unwrap().javascript_compiled);
    let original = url(p, "index.html");
    let bundle = fs::read_to_string(p.join("dist").join(original.trim_start_matches('/'))).unwrap();
    assert!(
        bundle.contains("asset message one") && bundle.contains("asset-logo-"),
        "{bundle}"
    );
    assert!(
        fs::read_dir(p.join("dist/_next-rust/js"))
            .unwrap()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "svg"))
    );
    assert!(!b.build(BuildMode::Incremental).unwrap().javascript_compiled);
    write(p, "frontend/message.txt", "asset message two");
    let report = b.build(BuildMode::Incremental).unwrap();
    assert!(report.javascript_compiled);
    assert_ne!(url(p, "index.html"), original);
    write(
        p,
        "frontend/main.ts",
        "import secret from './.env.txt'; console.log(secret);",
    );
    write(p, "frontend/.env.txt", "private");
    assert!(b.build(BuildMode::Incremental).is_err());
    write(
        p,
        "tisser.toml",
        "[javascript]\nenabled=true\n[javascript.entries]\n'app.js'='main.ts'\n[javascript.loaders]\npem='text'",
    );
    assert!(b.build(BuildMode::Incremental).is_err());
}

use super::{InitOptions, Linter, PackageManager, ProjectFiles, Scripts};
use serde_json::{Map, Value, json};

pub(super) fn add(
    files: &mut ProjectFiles,
    options: &InitOptions,
    config: &mut String,
) -> anyhow::Result<String> {
    let mut tags = String::new();
    let mut dependencies = Map::new();
    let mut scripts = Map::new();
    let external_ts = options.scripts == Scripts::Typescript && !options.native_javascript;
    // typescript-eslint currently supports TypeScript through 6.0.x.
    let typescript_version = if options.linter == Linter::Eslint {
        "~6.0.3"
    } else {
        "^7.0.2"
    };
    if options.scripts != Scripts::None {
        let (path, code) = match options.scripts {
            Scripts::Javascript => (
                "public/app.js",
                "document.addEventListener('DOMContentLoaded', () => console.log('Tisser ready'));\n",
            ),
            Scripts::Typescript => (
                "frontend/app.ts",
                "const message: string = 'Tisser ready';\ndocument.addEventListener('DOMContentLoaded', () => console.log(message));\n",
            ),
            Scripts::None => unreachable!(),
        };
        files.insert(path, code);
        tags.push_str("  <script type=\"module\" src=\"/app.js\"></script>\n");
        if options.native_javascript {
            config.push_str("\n[javascript]\nenabled = true\nsource_dir = \"frontend\"\n[javascript.entries]\n\"app.js\" = \"app.ts\"\n");
        }
    }
    if options.scripts == Scripts::Typescript {
        let tsconfig = json!({"compilerOptions":{
            "target":"ES2022", "module":"ESNext", "moduleResolution":"Bundler", "strict":true,
            "rootDir":"frontend", "outDir":"public", "noEmit":!external_ts, "skipLibCheck":true
        }, "include":["frontend/**/*.ts","frontend/**/*.tsx"]});
        files.insert(
            "tsconfig.json",
            serde_json::to_string_pretty(&tsconfig)? + "\n",
        );
        if options.typecheck || external_ts {
            dependencies.insert("typescript".into(), json!(typescript_version));
            scripts.insert("typecheck".into(), json!("tsc --noEmit"));
        }
    }
    match options.linter {
        Linter::None => {}
        Linter::Biome => {
            dependencies.insert("@biomejs/biome".into(), json!("^2.6.10"));
            scripts.insert("lint".into(), json!("biome lint"));
            let mut biome = json!({
                "files": {"includes": ["frontend/**", "public/*.js"]},
                "linter": {"enabled": true},
                "formatter": {"enabled": true},
            });
            if options.tailwind {
                biome["css"] = json!({"parser": {"tailwindDirectives": true}});
            }
            files.insert("biome.json", serde_json::to_string_pretty(&biome)? + "\n");
        }
        Linter::Eslint => {
            dependencies.insert("eslint".into(), json!("^10.16.0"));
            dependencies.insert("@eslint/js".into(), json!("^10.0.1"));
            dependencies.insert("globals".into(), json!("^17.15.0"));
            let mut source =
                String::from("import js from '@eslint/js';\nimport globals from 'globals';\n");
            if options.scripts == Scripts::Typescript {
                dependencies.insert("typescript-eslint".into(), json!("^8.75.0"));
                dependencies.insert("typescript".into(), json!(typescript_version));
                source.push_str("import tseslint from 'typescript-eslint';\nexport default [js.configs.recommended, ...tseslint.configs.recommended, { files: ['frontend/**/*.ts'], languageOptions: { globals: globals.browser } }];\n");
                scripts.insert("lint".into(), json!("eslint frontend"));
            } else {
                source.push_str("export default [js.configs.recommended, { files: ['public/**/*.js'], languageOptions: { globals: globals.browser } }];\n");
                scripts.insert("lint".into(), json!("eslint public/app.js"));
            }
            files.insert("eslint.config.mjs", source);
        }
    }
    if options.tailwind {
        dependencies.insert("tailwindcss".into(), json!("^4.3.5"));
        dependencies.insert("@tailwindcss/cli".into(), json!("^4.3.5"));
        scripts.insert(
            "css:tailwind".into(),
            json!("tailwindcss -i frontend/styles/tailwind.css --minify"),
        );
        files.insert(
            "frontend/styles/tailwind.css",
            "@import \"tailwindcss\";\n@source \"../../app\";\n",
        );
        tags.push_str("  <link rel=\"stylesheet\" href=\"/tailwind.css\">\n");
    }
    if options.tailwind || external_ts || options.typecheck {
        config.push_str(&format!(
            "\n[tooling]\ntailwind = {}\ntypescript_emit = {}\ntypecheck = {}\n",
            options.tailwind, external_ts, options.typecheck
        ));
    }
    if options.package_manager != PackageManager::None {
        let package = json!({"name":options.name.to_ascii_lowercase(),"private":true,"type":"module","scripts":scripts,"devDependencies":dependencies});
        files.insert(
            "package.json",
            serde_json::to_string_pretty(&package)? + "\n",
        );
    }
    Ok(tags)
}

pub(super) fn needs_install(files: &ProjectFiles) -> bool {
    files
        .0
        .get("package.json")
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|json| {
            json.get("devDependencies")
                .and_then(Value::as_object)
                .map(|map| !map.is_empty())
        })
        .unwrap_or(false)
}

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::tempdir;
use tisser::{
    StaticEntry, StaticRecord,
    build::{BuildMode, Builder, RebuildReason},
    static_collection,
};

const PATTERN: &str = "shop/[product-slug]";
const PAGE: &str = "{# use static #}\n<h1>{{ data.name }}</h1>{{ data.price }} {{ data.category }}";
const FRAGMENT: &str = "<p>{{ data.name }} {{ data.price }}</p>";

#[derive(Clone)]
struct Product {
    id: u64,
    slug: String,
    price: u64,
    revision: u64,
    category: String,
    published: bool,
}
impl Product {
    fn new(id: u64, slug: &str) -> Self {
        Self {
            id,
            slug: slug.into(),
            price: id * 100,
            revision: 1,
            category: "Books".into(),
            published: true,
        }
    }
    fn entry(&self) -> StaticEntry<u64> {
        StaticEntry::slug(self.id, &self.slug, self.revision.to_string())
    }
    fn record(&self) -> StaticRecord<u64> {
        StaticRecord {
            id: self.id,
            revision: self.revision.to_string(),
            data: json!({"name":format!("Product {}", self.id), "price":self.price, "category":self.category}),
        }
    }
}

#[derive(Default)]
struct Db {
    products: Mutex<Vec<Product>>,
    index_calls: AtomicUsize,
    batches: Mutex<Vec<Vec<u64>>>,
}
impl Db {
    fn builder(self: &Arc<Self>, root: &Path, version: &str) -> Builder {
        let index = self.clone();
        let load = self.clone();
        Builder::new(root)
            .with_static_collection(
                PATTERN,
                static_collection()
                    .index(move || {
                        index.index_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(index
                            .products
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|p| p.published)
                            .map(Product::entry)
                            .collect())
                    })
                    .load(move |ids| {
                        load.batches.lock().unwrap().push(ids.to_vec());
                        // Deliberately return results in an arbitrary order.
                        Ok(load
                            .products
                            .lock()
                            .unwrap()
                            .iter()
                            .rev()
                            .filter(|p| p.published && ids.contains(&p.id))
                            .map(Product::record)
                            .collect())
                    })
                    .batch_size(2)
                    .revision(version),
            )
            .with_static_params(|_| {
                anyhow::bail!("collection did not take precedence over full provider")
            })
    }
    fn clear(&self) {
        self.index_calls.store(0, Ordering::SeqCst);
        self.batches.lock().unwrap().clear();
    }
}

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn site(root: &Path, page: &str) {
    write(root, "app/shop/[product-slug]/page.html", page);
    write(root, "app/shop/[product-slug]/fragment.html", FRAGMENT);
    write(root, "app/shop/[product-slug]/params.json", "not used");
    write(
        root,
        "next-rust.toml",
        "[site]\nbase_url='https://shop.test'\n[sitemap]\nenabled=true\nlastmod='off'\n",
    );
    write(root, "sitemap.toml", "mode='opt-out'\n");
}
fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let dist = root.join("dist").canonicalize().unwrap();
    walkdir::WalkDir::new(&dist)
        .into_iter()
        .map(Result::unwrap)
        .filter(|file| file.file_type().is_file())
        .map(|file| {
            (
                file.path()
                    .strip_prefix(&dist)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                fs::read(file.path()).unwrap(),
            )
        })
        .collect()
}
fn assert_clean(db: &Arc<Db>, root: &Path, page: &str) {
    let clean = tempdir().unwrap();
    site(clean.path(), page);
    db.builder(clean.path(), "1")
        .build(BuildMode::Full)
        .unwrap();
    assert_eq!(files(root), files(clean.path()));
    db.clear();
}

#[test]
fn collection_reuses_rows_across_restarts_and_tracks_real_route_changes() {
    let root = tempdir().unwrap();
    let p = root.path();
    site(p, PAGE);
    let db = Arc::new(Db::default());
    *db.products.lock().unwrap() = vec![
        Product::new(1, "a"),
        Product::new(2, "b"),
        Product::new(3, "c"),
    ];
    let cold = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!((cold.pages.built, cold.fragments.built), (3, 3));
    assert_eq!(
        (
            cold.collections.indexed,
            cold.collections.loaded,
            cold.collections.reused
        ),
        (3, 3, 0)
    );
    assert_eq!(db.index_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.batches
            .lock()
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
    assert!(cold.to_string().contains("3 indexed, 3 loaded, 0 reused"));
    let first = p.join("dist").canonicalize().unwrap();
    db.clear();
    let warm = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (warm.pages.built, warm.pages.reused, warm.fragments.reused),
        (0, 3, 3)
    );
    assert_eq!(
        (
            warm.collections.index_queries,
            warm.collections.loaded,
            warm.collections.reused
        ),
        (1, 0, 3)
    );
    assert!(db.batches.lock().unwrap().is_empty());
    assert_eq!(p.join("dist").canonicalize().unwrap(), first);

    {
        let mut products = db.products.lock().unwrap();
        products[1].price = 999;
        products[1].revision += 1;
    }
    db.clear();
    let change = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            change.pages.built,
            change.pages.reused,
            change.collections.loaded
        ),
        (1, 2, 1)
    );
    assert_eq!(*db.batches.lock().unwrap(), vec![vec![2]]);
    assert!(
        fs::read_to_string(p.join("dist/shop/b/index.html"))
            .unwrap()
            .contains("999")
    );
    assert_eq!(
        change.rebuild_reasons.get(&RebuildReason::ChangedInput),
        Some(&2)
    );
    assert_clean(&db, p, PAGE);

    let page = format!("{PAGE}<footer>new template</footer>");
    write(p, "app/shop/[product-slug]/page.html", &page);
    let template = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            template.pages.built,
            template.fragments.reused,
            template.collections.loaded
        ),
        (3, 3, 0)
    );
    assert!(
        template
            .rebuild_reasons
            .contains_key(&RebuildReason::ChangedDependency)
    );
    assert_clean(&db, p, &page);

    // A joined category revision forms part of the app's per-product revision.
    {
        let mut products = db.products.lock().unwrap();
        products[0].category = "Rare Books".into();
        products[0].revision += 1;
    }
    let joined = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!((joined.pages.built, joined.collections.loaded), (1, 1));
    assert_clean(&db, p, &page);

    {
        let mut products = db.products.lock().unwrap();
        products[0].slug = "renamed".into();
        products[0].revision += 1;
        products[1].published = false;
        products.retain(|p| p.id != 3);
        products.push(Product::new(4, "new"));
    }
    let changes = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            changes.pages.built,
            changes.pages.removed,
            changes.collections.loaded
        ),
        (2, 3, 2)
    );
    assert!(!p.join("dist/shop/a/index.html").exists());
    assert!(!p.join("dist/shop/b/index.html").exists());
    assert!(!p.join("dist/shop/c/index.html").exists());
    let xml = fs::read_to_string(p.join("dist/sitemap.xml")).unwrap();
    assert!(xml.contains("/shop/renamed/") && !xml.contains("/shop/a/"));
    assert_clean(&db, p, &page);
    db.products.lock().unwrap().clear();
    let empty = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            empty.pages.removed,
            empty.fragments.removed,
            empty.collections.loaded
        ),
        (2, 2, 0)
    );
    assert_clean(&db, p, &page);
}

#[test]
fn missing_corrupt_and_incompatible_payloads_refetch_without_rerendering_good_html() {
    let root = tempdir().unwrap();
    let p = root.path();
    site(p, PAGE);
    let db = Arc::new(Db::default());
    *db.products.lock().unwrap() = vec![Product::new(1, "a"), Product::new(2, "b")];
    db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    let manifest: Value =
        serde_json::from_slice(&fs::read(p.join(".next-rust/manifest.json")).unwrap()).unwrap();
    let path = |id: &str| {
        p.join(format!(
            ".next-rust/collection-data/{}.json",
            manifest["collections"][PATTERN]["rows"][id]["payload"]
                .as_str()
                .unwrap()
        ))
    };
    fs::write(path("1"), "broken").unwrap();
    fs::remove_file(path("2")).unwrap();
    db.clear();
    let repaired = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            repaired.collections.loaded,
            repaired.pages.built,
            repaired.pages.reused
        ),
        (2, 0, 2)
    );
    assert!(path("1").is_file() && path("2").is_file());
    let versioned = db.builder(p, "2").build(BuildMode::Incremental).unwrap();
    assert_eq!(versioned.collections.loaded, 2);
    assert_eq!(
        db.builder(p, "2")
            .build(BuildMode::Incremental)
            .unwrap()
            .collections
            .loaded,
        0
    );
    assert_eq!(
        db.builder(p, "2")
            .build(BuildMode::Full)
            .unwrap()
            .collections
            .loaded,
        2
    );
    let active = p.join("dist").canonicalize().unwrap();
    let manifest_path = active.parent().unwrap().join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["collections"][PATTERN] = json!({"version": 0, "unsupported_format": true});
    fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let repaired = db.builder(p, "2").build(BuildMode::Incremental).unwrap();
    assert_eq!((repaired.collections.loaded, repaired.pages.built), (2, 0));
}

#[test]
fn indexed_collection_payloads_repair_corruption_and_reuse_valid_stamps() {
    let root = tempdir().unwrap();
    let p = root.path();
    site(p, PAGE);
    let config = p.join("next-rust.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("\n[cache]\nincremental_index=true\n");
    fs::write(config, text).unwrap();
    let db = Arc::new(Db::default());
    *db.products.lock().unwrap() = vec![Product::new(1, "a"), Product::new(2, "b")];
    db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    let manifest: Value =
        serde_json::from_slice(&fs::read(p.join(".next-rust/manifest.json")).unwrap()).unwrap();
    let row = &manifest["collections"][PATTERN]["rows"]["1"];
    let payload = p.join(format!(
        ".next-rust/collection-data/{}.json",
        row["payload"].as_str().unwrap()
    ));
    let unchanged = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (unchanged.collections.loaded, unchanged.pages.reused),
        (0, 2)
    );
    fs::write(&payload, "broken").unwrap();
    let repaired = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!((repaired.collections.loaded, repaired.pages.reused), (1, 2));
    assert!(fs::read_to_string(payload).unwrap().contains("Product 1"));
}

#[test]
fn failed_publication_never_reuses_an_uncommitted_collection_revision() {
    let root = tempdir().unwrap();
    let p = root.path();
    site(p, PAGE);
    let db = Arc::new(Db::default());
    db.products.lock().unwrap().push(Product::new(1, "a"));
    db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    let original_manifest = fs::read(p.join(".next-rust/manifest.json")).unwrap();
    let active = p.join("dist").canonicalize().unwrap();
    {
        let mut products = db.products.lock().unwrap();
        products[0].price = 999;
        products[0].revision += 1;
    }
    write(p, "dist/conflict/keep.txt", "unmanaged");
    write(p, "public/conflict", "asset");
    db.clear();
    assert!(db.builder(p, "1").build(BuildMode::Incremental).is_err());
    assert_eq!(*db.batches.lock().unwrap(), vec![vec![1]]);
    assert_eq!(p.join("dist").canonicalize().unwrap(), active);
    assert_eq!(
        fs::read(p.join(".next-rust/manifest.json")).unwrap(),
        original_manifest
    );
    assert!(
        !fs::read_to_string(p.join("dist/shop/a/index.html"))
            .unwrap()
            .contains("999")
    );
    fs::remove_dir_all(p.join("dist/conflict")).unwrap();
    fs::remove_file(p.join("public/conflict")).unwrap();
    db.clear();
    let recovered = db.builder(p, "1").build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (recovered.collections.loaded, recovered.pages.built),
        (1, 1)
    );
    assert_eq!(*db.batches.lock().unwrap(), vec![vec![1]]);
    assert_clean(&db, p, PAGE);
}

#[test]
fn changed_revisions_retry_and_inconsistent_batches_never_advance_checkpoint() {
    let root = tempdir().unwrap();
    let p = root.path();
    write(p, "app/shop/[product-slug]/page.html", "{{ data.name }}");
    let indexes = Arc::new(AtomicUsize::new(0));
    let index_count = indexes.clone();
    let state = Arc::new(AtomicUsize::new(0));
    let index_state = state.clone();
    let load_state = state.clone();
    let builder = Builder::new(p).with_static_collection(
        PATTERN,
        static_collection()
            .index(move || {
                let call = index_count.fetch_add(1, Ordering::SeqCst);
                let state = index_state.load(Ordering::SeqCst);
                let rev = if state == 0 {
                    if call == 0 { "1" } else { "2" }
                } else {
                    "3"
                };
                let mut index = vec![StaticEntry::slug(1_u64, "a", rev)];
                if state == 4 {
                    index.push(StaticEntry::slug(1, "b", rev));
                }
                if state == 5 {
                    index.push(StaticEntry::slug(2, "a", rev));
                }
                Ok(index)
            })
            .load(move |_| match load_state.load(Ordering::SeqCst) {
                2 => Ok(vec![]),
                3 => Ok(vec![StaticRecord {
                    id: 2_u64,
                    revision: "3".into(),
                    data: json!({"name":"Unexpected"}),
                }]),
                _ => Ok(vec![StaticRecord {
                    id: 1_u64,
                    revision: "2".into(),
                    data: json!({"name":"Good"}),
                }]),
            }),
    );
    let first = builder.build(BuildMode::Incremental).unwrap();
    assert_eq!(
        (
            first.collections.index_queries,
            first.collections.retries,
            first.collections.loaded
        ),
        (2, 1, 2)
    );
    let manifest = fs::read(p.join(".next-rust/manifest.json")).unwrap();
    let published = p.join("dist").canonicalize().unwrap();
    for (failure, expected) in [
        (1, "revision changed"),
        (2, "missing loaded"),
        (3, "unexpected collection ID"),
        (4, "duplicate ID"),
        (5, "duplicate path"),
    ] {
        state.store(failure, Ordering::SeqCst);
        let error = format!("{:#}", builder.build(BuildMode::Incremental).unwrap_err());
        assert!(error.contains(expected), "{error}");
        assert_eq!(p.join("dist").canonicalize().unwrap(), published);
        assert_eq!(
            fs::read(p.join(".next-rust/manifest.json")).unwrap(),
            manifest
        );
        assert_eq!(
            fs::read_to_string(p.join("dist/shop/a/index.html")).unwrap(),
            "Good"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_collection_supports_typed_ids_and_explicit_route_parameters() {
    let root = tempdir().unwrap();
    let p = root.path();
    write(
        p,
        "app/[category]/[slug]/page.html",
        "{{ params.category }} {{ params.slug }} {{ data.name }}",
    );
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let builder = Builder::new(p).with_static_collection(
        "[category]/[slug]",
        static_collection()
            .index_async(|| async {
                tokio::task::yield_now().await;
                Ok(vec![StaticEntry {
                    id: "uuid-product".to_owned(),
                    params: json!({"category":"books","slug":"a"}),
                    revision: "2026-12-08T12:00:00.123456Z".into(),
                }])
            })
            .load_async(move |ids: Vec<String>| {
                let calls = calls.clone();
                async move {
                    tokio::task::yield_now().await;
                    calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(ids, vec!["uuid-product"]);
                    Ok(vec![StaticRecord {
                        id: ids[0].clone(),
                        revision: "2026-12-08T12:00:00.123456Z".into(),
                        data: json!({"name":"A"}),
                    }])
                }
            }),
    );
    builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!(
        fs::read_to_string(p.join("dist/books/a/index.html")).unwrap(),
        "books a A"
    );
    let warm = builder.rebuild(BuildMode::Incremental).await.unwrap();
    assert_eq!(warm.collections.loaded, 0);
    builder.load_runtime_async().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

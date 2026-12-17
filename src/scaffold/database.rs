use super::{InitOptions, Orm, ProjectFiles, Starter};

pub(super) fn dependencies(options: &InitOptions) -> &'static str {
    match (options.orm, options.diesel_async) {
        (Orm::None, _) => "",
        (Orm::Sqlx, _) => {
            "sqlx = { version = \"0.9.1\", default-features = false, features = [\"runtime-tokio\", \"sqlite\"] }\nserde_json = \"1\"\n"
        }
        (Orm::Seaorm, _) => {
            "sea-orm = { version = \"2.0.4\", default-features = false, features = [\"runtime-tokio-rustls\", \"sqlx-sqlite\", \"macros\"] }\nserde_json = \"1\"\n"
        }
        (Orm::Diesel, false) => {
            "diesel = { version = \"~2.4.1\", features = [\"sqlite\"] }\nserde_json = \"1\"\n"
        }
        (Orm::Diesel, true) => {
            "diesel = { version = \"~2.4.1\", features = [\"sqlite\"] }\ndiesel-async = { version = \"0.10.1\", features = [\"sqlite\"] }\nserde_json = \"1\"\n"
        }
    }
}

const SQLX: &str = r#"async fn example_title(url: &str) -> anyhow::Result<String> {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await?;
    Ok(sqlx::query_scalar("SELECT 'SQLx example'")
        .fetch_one(&db)
        .await?)
}
"#;
const SEAORM: &str = r#"async fn example_title(url: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    let db = Database::connect(url).await?;
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT 'SeaORM example' AS title".to_owned(),
        ))
        .await?
        .context("missing example row")?;
    Ok(row.try_get("", "title")?)
}
"#;
const DIESEL: &str = r#"fn example_title(url: &str) -> anyhow::Result<String> {
    use diesel::{Connection, RunQueryDsl, SqliteConnection, dsl::sql, sql_types::Text};

    let mut db = SqliteConnection::establish(url)?;
    Ok(diesel::select(sql::<Text>("'Diesel example'")).get_result(&mut db)?)
}
"#;
const DIESEL_ASYNC: &str = r#"async fn example_title(url: &str) -> anyhow::Result<String> {
    use diesel::{SqliteConnection, dsl::sql, sql_types::Text};
    use diesel_async::{
        AsyncConnection, RunQueryDsl, sync_connection_wrapper::SyncConnectionWrapper,
    };

    let mut db = SyncConnectionWrapper::<SqliteConnection>::establish(url).await?;
    Ok(diesel::select(sql::<Text>("'Async Diesel example'"))
        .get_result(&mut db)
        .await?)
}
"#;

const STATIC_ASYNC: &str = r#"pub fn configure(builder: Builder) -> anyhow::Result<Builder> {
    let url = builder
        .backend_env()?
        .get_secret("DATABASE_URL")?
        .unwrap_or_else(|| tisser::env::SecretString::new("__DATABASE_URL__"));
    Ok(builder.with_static_params_async(move |pattern| {
        let url = url.clone();
        async move {
            if pattern != "database/[slug]" {
                return Ok(None);
            }
            let title = example_title(url.expose_secret()).await?;
            Ok(Some(vec![
                serde_json::json!({"slug":"demo", "title":title}),
            ]))
        }
    }))
}
"#;
const STATIC_SYNC: &str = r#"pub fn configure(builder: Builder) -> anyhow::Result<Builder> {
    let url = builder
        .backend_env()?
        .get_secret("DATABASE_URL")?
        .unwrap_or_else(|| tisser::env::SecretString::new("__DATABASE_URL__"));
    Ok(builder.with_static_params(move |pattern| {
        if pattern != "database/[slug]" {
            return Ok(None);
        }
        let title = example_title(url.expose_secret())?;
        Ok(Some(vec![
            serde_json::json!({"slug":"demo", "title":title}),
        ]))
    }))
}
"#;

const API: &str = r#"pub fn api(builder: &Builder, router: Router) -> anyhow::Result<Router> {
    let url = builder
        .backend_env()?
        .get_secret("DATABASE_URL")?
        .unwrap_or_else(|| tisser::env::SecretString::new("__DATABASE_URL__"));
    Ok(router.route(
        "/api/database",
        get(move || {
            let url = url.clone();
            async move {
__EXAMPLE_QUERY__
                result
                    .map(Json)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            }
        }),
    ))
}
"#;

pub(super) fn add(files: &mut ProjectFiles, options: &InitOptions) {
    let (source, database_url) = match (options.orm, options.diesel_async) {
        (Orm::None, _) => return,
        (Orm::Sqlx, _) => (SQLX, "sqlite::memory:"),
        (Orm::Seaorm, _) => (SEAORM, "sqlite::memory:"),
        (Orm::Diesel, false) => (DIESEL, ":memory:"),
        (Orm::Diesel, true) => (DIESEL_ASYNC, ":memory:"),
    };
    let sync = options.orm == Orm::Diesel && !options.diesel_async;
    let module = if options.starter == Starter::ApiOnly {
        let query = if sync {
            "                let result = tokio::task::spawn_blocking(move || example_title(url.expose_secret()))\n                    .await\n                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;"
        } else {
            "                let result = example_title(url.expose_secret()).await;"
        };
        format!(
            "use tisser::{{\n    axum::{{Json, Router, http::StatusCode, routing::get}},\n    build::Builder,\n}};\n\n{source}\n{}",
            API.replace("__EXAMPLE_QUERY__", query)
        )
    } else {
        let provider = if sync { STATIC_SYNC } else { STATIC_ASYNC };
        format!("use tisser::build::Builder;\n\n{source}\n{provider}")
    };
    files.insert(
        "src/data.rs",
        module.replace("__DATABASE_URL__", database_url),
    );
    if options.starter != Starter::ApiOnly {
        files.insert("app/database/[slug]/page.html", "{# use static #}\n<h1>{{ data.title }}</h1>\n<p>Application-owned database provider.</p>\n");
        files.insert(
            "app/database/[slug]/test-render.json",
            r#"[{"params":{"slug":"demo"},"data":{"title":"Database fixture"}}]"#,
        );
    }
    files.insert(
        ".env.example",
        format!("# Server-only values. Copy to .env or .env.local.\nDATABASE_URL={database_url}\n"),
    );
}

//! Fixture-only template validation. No runtime data provider or ISR cache is
//! involved, and the validation pipeline never publishes its rendered output.
use super::{
    discovery::{endpoint_path, normalize_rows, read_json},
    manifest::StaticRow,
    runtime::{RuntimeRoute, RuntimeSite},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{collections::BTreeSet, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    #[serde(default = "empty_object")]
    params: Value,
    data: Value,
}
fn empty_object() -> Value {
    Value::Object(Map::new())
}

fn load(path: &Path) -> Result<Option<Vec<Fixture>>> {
    read_json(path)?
        .map(|value| {
            let fixtures: Vec<Fixture> = serde_json::from_value(value)
                .with_context(|| format!("parse fixture {}", path.display()))?;
            for fixture in &fixtures {
                ensure!(
                    fixture.params.is_object() && fixture.data.is_object(),
                    "fixture params and data must be objects in {}",
                    path.display()
                );
            }
            Ok(fixtures)
        })
        .transpose()
}

pub(super) fn static_rows(directory: &Path) -> Result<Option<Vec<StaticRow>>> {
    let Some(fixtures) = load(&directory.join("test-render.json"))? else {
        return Ok(None);
    };
    let mut rows = Vec::with_capacity(fixtures.len());
    for fixture in fixtures {
        let mut data = fixture.data.as_object().expect("validated fixture").clone();
        for (name, value) in fixture.params.as_object().expect("validated params") {
            ensure!(
                data.get(name).is_none_or(|field| field == value),
                "fixture data conflicts with route parameter {name}"
            );
            data.insert(name.clone(), value.clone());
        }
        rows.push(Value::Object(data));
    }
    Ok(Some(normalize_rows(rows)))
}

pub(super) fn validate_runtime(
    app: &Path,
    site: &RuntimeSite,
    routes: &[RuntimeRoute],
) -> Result<usize> {
    let mut rendered = 0;
    for route in routes.iter().filter(|route| !route.private_static) {
        let directory = app.join(route.pattern.name());
        let filename = format!("{}.test.json", route.filename.trim_end_matches(".html"));
        let specific = directory.join(&filename);
        let fixtures = match load(&specific)? {
            Some(fixtures) => fixtures,
            None => load(&directory.join("test-render.json"))?.with_context(|| format!(
                "missing test-render fixtures for app/{} (expected {filename} or test-render.json)", route.source))?,
        };
        ensure!(
            !fixtures.is_empty(),
            "test-render requires at least one fixture for app/{}",
            route.source
        );
        let mut paths = BTreeSet::new();
        for fixture in fixtures {
            let (path, params) = route
                .pattern
                .expand(&fixture.params)
                .with_context(|| format!("invalid test-render params for app/{}", route.source))?;
            let canonical =
                endpoint_path(&route.filename, &path, site.config.routing.trailing_slash);
            ensure!(
                paths.insert(canonical.clone()),
                "duplicate test-render fixture {canonical}"
            );
            site.render_route_with_data(route, canonical.clone(), params, Some(fixture.data))
                .with_context(|| format!("test render app/{} at {canonical}", route.source))?
                .context("fixture returned no rendered page")?;
            rendered += 1;
        }
    }
    Ok(rendered)
}

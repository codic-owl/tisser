//! Database-agnostic, revision-indexed static data collections.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{future::Future, pin::Pin, sync::Arc};

/// A lightweight index row. IDs and revision tokens are application-defined.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StaticEntry<Id> {
    pub id: Id,
    pub params: Value,
    pub revision: String,
}
impl<Id> StaticEntry<Id> {
    /// Shorthand for a route with exactly one named dynamic segment.
    pub fn slug(id: Id, slug: impl Into<String>, revision: impl Into<String>) -> Self {
        Self {
            id,
            params: Value::String(slug.into()),
            revision: revision.into(),
        }
    }
}

/// Public template fields, identified by the ID and revision observed by the loader.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StaticRecord<Id> {
    pub id: Id,
    pub revision: String,
    pub data: Value,
}

type FutureResult<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;
pub(crate) enum Provider<Arg, T> {
    Sync(Arc<dyn Fn(Arg) -> Result<T> + Send + Sync>),
    Async(Arc<dyn Fn(Arg) -> FutureResult<T> + Send + Sync>),
}
impl<Arg, T> Provider<Arg, T> {
    pub(crate) fn call(&self, arg: Arg, runtime: Option<&tokio::runtime::Handle>) -> Result<T> {
        match self {
            Self::Sync(call) => call(arg),
            Self::Async(call) => runtime
                .context("asynchronous collection requires a runtime")?
                .block_on(async { call(arg).await }),
        }
    }
    fn is_async(&self) -> bool {
        matches!(self, Self::Async(_))
    }
}
pub(crate) type RawEntry = StaticEntry<String>;
pub(crate) type RawRecord = StaticRecord<String>;

/// Build one collection with ordinary application-owned index and batch queries.
pub struct CollectionBuilder;

pub fn static_collection() -> CollectionBuilder {
    CollectionBuilder
}

pub struct CollectionIndex<Id> {
    index: Provider<(), Vec<RawEntry>>,
    id: std::marker::PhantomData<fn() -> Id>,
}

fn encode_id<Id: Serialize>(id: Id) -> Result<String> {
    let value = serde_json::to_value(id)?;
    ensure!(
        value.is_string() || value.as_i64().is_some() || value.as_u64().is_some(),
        "collection IDs must serialize as strings or integers"
    );
    Ok(serde_json::to_string(&value)?)
}

fn entries<Id: Serialize>(rows: Vec<StaticEntry<Id>>) -> Result<Vec<RawEntry>> {
    rows.into_iter()
        .map(|row| {
            Ok(StaticEntry {
                id: encode_id(row.id)?,
                params: row.params,
                revision: row.revision,
            })
        })
        .collect()
}
fn records<Id: Serialize>(rows: Vec<StaticRecord<Id>>) -> Result<Vec<RawRecord>> {
    rows.into_iter()
        .map(|row| {
            Ok(StaticRecord {
                id: encode_id(row.id)?,
                revision: row.revision,
                data: row.data,
            })
        })
        .collect()
}

impl CollectionBuilder {
    pub fn index<Id, F>(self, index: F) -> CollectionIndex<Id>
    where
        Id: Serialize + DeserializeOwned + Send + 'static,
        F: Fn() -> Result<Vec<StaticEntry<Id>>> + Send + Sync + 'static,
    {
        CollectionIndex {
            index: Provider::Sync(Arc::new(move |()| entries(index()?))),
            id: std::marker::PhantomData,
        }
    }
    pub fn index_async<Id, F, Fut>(self, index: F) -> CollectionIndex<Id>
    where
        Id: Serialize + DeserializeOwned + Send + 'static,
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<StaticEntry<Id>>>> + Send + 'static,
    {
        CollectionIndex {
            index: Provider::Async(Arc::new(move |()| {
                let future = index();
                Box::pin(async move { entries(future.await?) })
            })),
            id: std::marker::PhantomData,
        }
    }
}

impl<Id: Serialize + DeserializeOwned + Send + 'static> CollectionIndex<Id> {
    pub fn load<F>(self, load: F) -> StaticCollection
    where
        F: Fn(&[Id]) -> Result<Vec<StaticRecord<Id>>> + Send + Sync + 'static,
    {
        StaticCollection {
            index: self.index,
            load: Provider::Sync(Arc::new(move |ids: Vec<String>| {
                let ids = ids
                    .iter()
                    .map(|id| serde_json::from_str(id))
                    .collect::<serde_json::Result<Vec<Id>>>()?;
                records(load(&ids)?)
            })),
            revision: "1".to_owned(),
            batch_size: 256,
        }
    }
    pub fn load_async<F, Fut>(self, load: F) -> StaticCollection
    where
        F: Fn(Vec<Id>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<StaticRecord<Id>>>> + Send + 'static,
    {
        let load = Arc::new(load);
        StaticCollection {
            index: self.index,
            load: Provider::Async(Arc::new(move |ids: Vec<String>| {
                let load = load.clone();
                Box::pin(async move {
                    let ids = ids
                        .iter()
                        .map(|id| serde_json::from_str(id))
                        .collect::<serde_json::Result<Vec<Id>>>()?;
                    records(load(ids).await?)
                })
            })),
            revision: "1".to_owned(),
            batch_size: 256,
        }
    }
}

pub struct StaticCollection {
    pub(crate) index: Provider<(), Vec<RawEntry>>,
    pub(crate) load: Provider<Vec<String>, Vec<RawRecord>>,
    pub(crate) revision: String,
    pub(crate) batch_size: usize,
}
impl StaticCollection {
    /// Bump when the query, data schema, or interpretation of revisions changes.
    pub fn revision(mut self, revision: impl Into<String>) -> Self {
        self.revision = revision.into();
        self
    }
    /// Bound each load query. The default is 256 IDs.
    pub fn batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }
    pub(crate) fn is_async(&self) -> bool {
        self.index.is_async() || self.load.is_async()
    }
}

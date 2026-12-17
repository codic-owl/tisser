//! Register application-owned Rust route providers and request middleware.
use crate::build::Builder;
use anyhow::Result;
use serde_json::Value;
use std::future::Future;

pub use tisser_codegen::app::{generate, generate_at};

// Distinct marker types make sync and async function items inferable without
// parsing authored Rust or choosing an executor for synchronous providers.
#[doc(hidden)]
pub struct SyncParams;
#[doc(hidden)]
pub struct AsyncParams;
#[doc(hidden)]
pub trait ParamsProvider<Mode> {
    fn install(self, builder: Builder, pattern: &str) -> Builder;
}
impl<F> ParamsProvider<SyncParams> for F
where
    F: Fn() -> Result<Vec<Value>> + Send + Sync + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_static_route_params(pattern, self)
    }
}
impl<F, Fut> ParamsProvider<AsyncParams> for F
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<Value>>> + Send + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_static_route_params_async(pattern, self)
    }
}
#[doc(hidden)]
pub fn register_params<P, Mode>(builder: Builder, pattern: &str, provider: P) -> Builder
where
    P: ParamsProvider<Mode>,
{
    provider.install(builder, pattern)
}

#[doc(hidden)]
pub trait DataProvider<Mode> {
    fn install(self, builder: Builder, pattern: &str) -> Builder;
}
impl<F> DataProvider<SyncParams> for F
where
    F: Fn(crate::data::Context) -> Result<Option<Value>> + Send + Sync + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_runtime_route_data(pattern, self)
    }
}
impl<F, Fut> DataProvider<AsyncParams> for F
where
    F: Fn(crate::data::Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
{
    fn install(self, builder: Builder, pattern: &str) -> Builder {
        builder.with_runtime_route_data_async(pattern, self)
    }
}
#[doc(hidden)]
pub fn register_data<P, Mode>(builder: Builder, pattern: &str, provider: P) -> Builder
where
    P: DataProvider<Mode>,
{
    provider.install(builder, pattern)
}

/// Configure a Builder with colocated providers and optional middleware, and
/// return it together with the auto-discovered API router.
#[macro_export]
macro_rules! app {
    ($builder:expr) => {{
        let configure = include!(concat!(env!("OUT_DIR"), "/tisser_app.rs"));
        let builder = configure($builder);
        let configure_api = include!(concat!(env!("OUT_DIR"), "/tisser_app_api.rs"));
        let router = configure_api(&builder);
        (builder, router)
    }};
}

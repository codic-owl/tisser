//! Build-time registration for Tisser applications.
#![forbid(unsafe_code)]

pub mod api;
pub mod app;
#[doc(hidden)]
pub mod guards;
#[doc(hidden)]
pub mod routing;

#[doc(hidden)]
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

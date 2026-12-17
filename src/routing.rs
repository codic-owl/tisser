//! Shared static route expansion and request-time pattern matching.
pub use tisser_codegen::routing::{RoutePattern, valid_segment};
pub(crate) use tisser_codegen::routing::{
    canonical_page, is_endpoint_file, is_fragment_file, is_route_group, request_segments,
};

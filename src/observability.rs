//! Opt-in request observability without logging query strings, headers or bodies.
use axum::{
    http::{HeaderValue, Method},
    response::Response,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Emit one structured JSON record per native response to stderr.
    pub request_logs: bool,
    /// Expose time until response headers, not transfer completion.
    pub server_timing: bool,
    /// Emit structured tracing events (compatible with application-owned OpenTelemetry).
    pub tracing: bool,
}
impl Config {
    pub(crate) fn enabled(self) -> bool {
        self.request_logs || self.server_timing || self.tracing
    }
    pub(crate) fn record(
        self,
        method: &Method,
        route: &str,
        start: Instant,
        response: &mut Response,
        rewritten: bool,
    ) {
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        if self.server_timing
            && let Ok(value) = HeaderValue::from_str(&format!("tisser;dur={duration_ms:.3}"))
        {
            response.headers_mut().append("server-timing", value);
        }
        if self.request_logs || self.tracing {
            let status = response.status().as_u16();
            let cache = response
                .headers()
                .get("x-next-rust-cache")
                .and_then(|value| value.to_str().ok())
                .filter(|value| {
                    matches!(
                        *value,
                        "HIT" | "MISS" | "STALE" | "BYPASS" | "PRIVATE_STATIC"
                    )
                });
            let request_id = response
                .extensions()
                .get::<crate::security::RequestId>()
                .map(crate::security::RequestId::as_str);
            if self.request_logs {
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"tisser.request","method":method.as_str(),"route":route,"status":status,"duration_ms":duration_ms,"cache":cache,"rewritten":rewritten,"request_id":request_id})
                );
            }
            if self.tracing {
                tracing::info!(target: "tisser::http", method = %method, route, status, duration_ms, cache = cache.unwrap_or("none"), rewritten, request_id = request_id.unwrap_or("none"), "request completed");
            }
        }
    }
}

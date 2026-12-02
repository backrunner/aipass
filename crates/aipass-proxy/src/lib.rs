//! Local proxy: routes inbound traffic to upstream targets with failover,
//! usage accounting, and cross-protocol conversion.
//!
//! Module layout:
//! - `config`: route/target/retry/proxy configuration types
//! - `state`: runtime state, resolved routes, health, errors
//! - `runtime`: `ProxyHandle` lifecycle and accept loop
//! - `selection`: route matching, target ordering, affinity, circuit breaking
//! - `upstream`: upstream clients, outbound proxy rules, headers, URLs
//! - `forward`: request body handling and the forwarding pipeline
//! - `endpoints`: locally-served endpoints (models, health)
//! - `sse`: SSE parsing, prefetching, conversion, usage tracking
//! - `usage`: SQLite usage store and record types
//! - `util`: small shared helpers

mod codex;
mod copilot;
pub use copilot::cli_headers as copilot_cli_headers;
pub use copilot::contract::{
    api as copilot_api, host as copilot_host, request_headers as copilot_request_headers,
    user_url as copilot_user_url, wire as copilot_model_wire,
};
mod gemini;
mod provider;
mod subscription;
pub use provider::ProviderProfile;
pub use subscription::{
    portable_subscription_call_id, subscription_history_call_ids, SubscriptionBackend,
    SubscriptionCodec, SubscriptionFuture, SubscriptionPrepareError, SubscriptionResponse,
    SubscriptionStream,
};
mod concurrency;
mod config;
mod diagnostics;
mod endpoints;
mod forward;
mod images;
mod model_routes;
mod rate_limit;
mod rejection;
mod routing;
mod runtime;
mod search;
pub use search::public_fetch_address;
mod selection;
pub use search::{
    ResolvedSearchApi, SearchApiConfig, SearchConfig, SearchModelConfig, SearchVendor,
};
mod shell_env;
mod sse;
mod state;
mod upstream;
mod usage;
mod util;
mod websocket;

pub use aipass_proxy_conversion::{supports, ConversionError, ProxyProtocol as Protocol};
pub use codex::{
    headers as codex_subscription_headers, models_url as codex_subscription_models_url,
};
pub use config::*;
pub use runtime::*;
pub use state::*;
pub use upstream::*;
pub use usage::*;
pub use websocket::capability::{
    websocket_config_key, Observation as WebsocketObservation, WebsocketCapabilityEvent,
};
pub use websocket::{probe_websocket, WebsocketProbeResult};

pub(crate) use aipass_proxy_conversion::{
    BuiltinConversionPlugin, ConversionPlugin, ProxyProtocol, StreamConverter, TokenUsage,
    UsageAccumulator,
};
pub(crate) use bytes::Bytes;
pub(crate) use concurrency::{capacity_response, ProviderAtCapacity, ProviderPermit};
pub(crate) use endpoints::*;
pub(crate) use forward::*;
pub(crate) use futures_util::{stream, Stream, StreamExt};
pub(crate) use http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
pub(crate) use http_body_util::{BodyExt, Full, StreamBody};
pub(crate) use hyper::body::{Frame, Incoming};
pub(crate) use hyper::service::service_fn;
pub(crate) use hyper_util::rt::TokioIo;
pub(crate) use rate_limit::{mark_rate_limited, retry_after};
pub(crate) use routing::*;
pub(crate) use rusqlite::{params, Connection};
pub(crate) use selection::*;
pub(crate) use serde::{Deserialize, Serialize};
pub(crate) use sse::*;
pub(crate) use std::collections::{HashMap, HashSet, VecDeque};
pub(crate) use std::convert::Infallible;
pub(crate) use std::error::Error as StdError;
pub(crate) use std::net::SocketAddr;
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::pin::Pin;
pub(crate) use std::sync::atomic::{AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Mutex, RwLock};
pub(crate) use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
pub(crate) use thiserror::Error;
pub(crate) use tokio::io::AsyncWriteExt;
pub(crate) use tokio::net::TcpListener;
pub(crate) use tokio::sync::oneshot;
pub(crate) use util::*;
pub(crate) use uuid::Uuid;
pub(crate) use zeroize::Zeroize;

#[cfg(test)]
mod tests;

/// Reuse the same subscription contract for CLI-owned account transports.
pub fn prepare_codex_subscription(body: serde_json::Value) -> Result<serde_json::Value, String> {
    let bytes = codex::prepare(bytes::Bytes::from(body.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid Codex request".into())
}

//! Frozen contract layer for `wt-radar`.
//!
//! This crate defines:
//! - [`pb`]: Generated gRPC & Protobuf types for the zero-code `HubSyncService`.
//! - [`domain`]: Idiomatic Rust domain models, salted BLAKE3 hashing, and proto conversions.
//! - [`policy`]: `.wtradar.toml` Policy-as-Code schema, defaults, built-in critical asset rules, and validation.
//! - [`ipc`]: Local daemon <-> IDE/client newline-delimited JSON protocol over Unix domain sockets / Windows named pipes.
//! - [`traits`]: Core async/sync abstraction traits (`StateStore`, `PubSubBus`, `FsWatcher`, `CollisionDetector`) and in-memory/mock implementations.

pub mod domain;
pub mod ipc;
pub mod policy;
pub mod traits;

/// Generated protobuf messages and tonic gRPC service/client definitions (`wt_radar.v1`).
#[allow(clippy::result_large_err)]
pub mod pb {
    tonic::include_proto!("wt_radar.v1");
}

pub use domain::{
    now_unix_ms, ChangeKind, CollisionEvent, CollisionTier, FileChange, HashedSymbol, LineRange,
    ProtoConversionError, SaltedHasher, Severity, SymbolKind, SyncStateDelta, WorktreeState,
};
pub use ipc::{
    decode_ndjson, default_pipe_name, default_socket_path, encode_ndjson, IpcError, IpcEvent,
    IpcRequest, IpcResponse, PROTOCOL_VERSION,
};
pub use policy::{
    AstLanguages, AstPolicy, CriticalAssetsPolicy, HooksPolicy, HubAuthConfig, HubPolicy,
    PolicyConfig, PolicyError, ProtectedRule, ResourceLimits, SeverityPolicy, WatcherPolicy,
};
pub use traits::{
    BusError, BusMessage, CollisionDetector, FsEvent, FsEventKind, FsWatcher, InMemoryPubSub,
    InMemoryStateStore, MockFsWatcher, PubSubBus, StateStore, StoreError, WatchError,
};

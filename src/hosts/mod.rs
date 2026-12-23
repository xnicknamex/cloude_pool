//! Hosts and storage accounts: the persistent registry, the localdisk
//! backend, and the deterministic fault wrapper. The backend contract lives
//! in the `cloude_pool_backend` SDK and is re-exported here. Real providers
//! are external plugins, and none is used before M8.

mod faulty;
mod health;
mod localdisk;
mod registry;

pub use cloude_pool_backend::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage,
    MAX_LIST_LIMIT, MAX_OBJECT_NAME_LEN, ObjectName, Quota, STREAM_BUFFER, Sink, StoredObject,
    Usage, check_list_limit, check_range,
};
pub use faulty::{Condition, Faults, FaultyBackend};
pub use health::{AccountHealth, AuthState, Health, HealthOptions, ProbeReport, Reachability};
pub use localdisk::{LOCALDISK, LocalDisk, LocalDiskConfig, LocalDiskPlugin};
pub use registry::{
    Account, AccountBackend, AccountId, Host, HostId, Lifecycle, MAX_LABEL_CHARS, PluginConfig,
    Registry, RegistryError, StoredConfig,
};

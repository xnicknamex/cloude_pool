//! Hosts and storage accounts: the persistent registry, the backend
//! contract, the localdisk backend, and the deterministic fault wrapper.
//! Real provider adapters arrive only at M8.

mod backend;
mod faulty;
mod localdisk;
mod registry;

pub use backend::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage,
    MAX_LIST_LIMIT, MAX_OBJECT_NAME_LEN, ObjectName, Quota, Sink, StoredObject, Usage,
};
pub use faulty::{Condition, Faults, FaultyBackend};
pub use localdisk::{LocalDisk, LocalDiskConfig, STREAM_BUFFER};
pub use registry::{
    Account, AccountBackend, AccountId, Host, HostId, Lifecycle, MAX_LABEL_CHARS, Registry,
    RegistryError,
};

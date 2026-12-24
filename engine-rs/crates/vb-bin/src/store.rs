//! The real-filesystem [`RegistryStore`] adapter lives in the shared
//! `vb-registry-fs` crate (the worker needs the identical adapter for its
//! arbitration pass, and `vb-bin` cannot be a dependency of `vb-workerd`).
//! This module re-exports it so every `crate::store::…` call site keeps
//! working unchanged.

pub use vb_registry_fs::FsRegistryStore;

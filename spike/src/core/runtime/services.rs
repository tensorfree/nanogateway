//! Services — a typed, dependency-injected registry of shared runtime services.
//!
//! FINDING F19: the core must not name any plugin's dependency. Before this,
//! `PluginDeps` had `fixture_store` and `session_registry` fields — concrete
//! plugin services baked into a shared core struct, so a new plugin needing
//! shared state edited the core. Now plugins fetch what they need *by type*
//! from a `TypeId`-keyed map; the composition root inserts the concrete shared
//! services once. The core enumerates nothing.
//!
//! Trait-object services (e.g. `Arc<dyn FixtureStore>`) are stored behind a
//! small concrete newtype owned by the plugin, since `dyn Trait` isn't `Any`.

use std::any::{type_name, Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};

/// A type-keyed bag of shared services. Cloneable (the values are `Arc`s), so it
/// rides inside `PluginDeps` and survives config reloads.
#[derive(Clone, Default)]
pub struct Services {
    map: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl Services {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a shared service, keyed by its concrete type.
    pub fn insert<T: Any + Send + Sync>(&mut self, service: Arc<T>) {
        self.map.insert(TypeId::of::<T>(), service);
    }

    /// Fetch a service by type, if present.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.map
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|svc| svc.downcast::<T>().ok())
    }

    /// Fetch a service by type, or fail loudly — a plugin asked for a service
    /// the composition root never provided. Names the type, not a plugin.
    pub fn require<T: Any + Send + Sync>(&self) -> Result<Arc<T>> {
        self.get::<T>().ok_or_else(|| {
            anyhow!(
                "no service of type `{}` registered — the composition root must provide it",
                type_name::<T>()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Thing(u32);

    #[test]
    fn insert_then_require_by_type() {
        let mut s = Services::new();
        s.insert(Arc::new(Thing(7)));
        assert_eq!(s.require::<Thing>().unwrap().0, 7);
    }

    #[test]
    fn missing_service_fails_with_type_name() {
        let s = Services::new();
        let err = s.require::<Thing>().unwrap_err().to_string();
        assert!(err.contains("Thing"), "error should name the missing type");
    }
}

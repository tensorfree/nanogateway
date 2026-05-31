//! Services — a typed, dependency-injected registry of shared runtime services.
//!
//! FINDING F19: the core must not name any plugin's dependency. Before this,
//! `LayerDeps` had `fixture_store` and `session_registry` fields — concrete
//! plugin services baked into a shared core struct, so a new plugin needing
//! shared state edited the core. Now plugins fetch what they need *by type*
//! from a `TypeId`-keyed map; the composition root inserts the concrete shared
//! services once. The core enumerates nothing.
//!
//! Trait-object services (e.g. `Arc<dyn FixtureStore>`) are stored behind a
//! small concrete newtype owned by the plugin, since `dyn Trait` isn't `Any`.

use std::any::{type_name, Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};

/// A type-keyed bag of shared services. Cloneable (the values are `Arc`s), so it
/// rides inside `LayerDeps` and survives config reloads.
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

/// A type-keyed registry of **persistent** services — the ones that must OUTLIVE
/// a config reload (a plugin's store, counters, pools). A plugin lazily creates
/// its state here via [`Persistent::get_or_insert`]: the first build makes it,
/// every reload finds the existing one. The composition root holds ONE `Persistent`
/// and threads the *same* handle (it's `Arc`-shared) into each generation, so
/// re-composing the chain never wipes plugin state. The core names nothing — it's
/// `TypeId`-keyed, like [`Services`]; only the plugin knows the concrete type.
#[derive(Clone, Default)]
pub struct Persistent {
    map: Arc<Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>>,
}

impl Persistent {
    pub fn new() -> Self {
        Self::default()
    }

    /// This plugin's persistent service, created once if absent. Across a reload
    /// the same handle is threaded in, so the existing value is returned and state
    /// survives. `f` runs only on first insert.
    pub fn get_or_insert<T: Any + Send + Sync>(&self, f: impl FnOnce() -> Arc<T>) -> Arc<T> {
        let mut map = self.map.lock().expect("persistent registry poisoned");
        let entry = map.entry(TypeId::of::<T>()).or_insert_with(|| {
            let value: Arc<dyn Any + Send + Sync> = f();
            value
        });
        entry
            .clone()
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("Persistent is TypeId-keyed; downcast cannot fail"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Thing(u32);

    #[test]
    fn persistent_creates_once_then_reuses() {
        let p = Persistent::new();
        let a = p.get_or_insert::<Thing>(|| Arc::new(Thing(1)));
        // A "reload" reuses the SAME handle — the factory must NOT run again.
        let b = p.clone().get_or_insert::<Thing>(|| panic!("must reuse, not recreate"));
        assert!(Arc::ptr_eq(&a, &b), "same instance survives across the clone");
        assert_eq!(b.0, 1);
    }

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

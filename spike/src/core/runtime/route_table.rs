//! RouteTable — resolves the route surface from many mount sources, detecting
//! conflicts at config-processing time. Pure; testable without any HTTP router.
//!
//! FINDING F12: route existence is a *projection* of Providers (F4) plus
//! control-plane plugins — i.e. **many independent sources mount onto one
//! surface**. Collisions (two providers claiming `/v1/llm`) are inevitable and
//! must fail-fast at boot, with both sources named — same discipline as the
//! Capability DAG. The Composer must NOT silently last-write-wins into a map.
//!
//! This struct is deliberately separable from the real router: you unit-test
//! "these mounts conflict" without standing up axum.

use std::collections::HashMap;

use crate::domain::names::RoutePath;
use crate::domain::provider::RouteMount;

/// Who mounted a route — a Provider id or a plugin name. Named so conflict
/// errors can point at *both* colliding sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountSource(pub String);

impl MountSource {
    pub fn provider(id: &str) -> Self { MountSource(format!("provider:{id}")) }
    pub fn layer(name: &str) -> Self { MountSource(format!("layer:{name}")) }
}

/// A resolved, conflict-free route table.
#[derive(Debug, Default)]
pub struct RouteTable {
    routes: HashMap<RoutePath, (MountSource, RouteMount)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteConflict {
    pub path: RoutePath,
    pub first: MountSource,
    pub second: MountSource,
}

impl std::fmt::Display for RouteConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "route conflict on '{}': mounted by both {} and {}",
            self.path.as_str(),
            self.first.0,
            self.second.0
        )
    }
}

impl std::error::Error for RouteConflict {}

impl RouteTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one mount. Fails (without mutating) if the path is already claimed
    /// by a different source — the conflict names both sources.
    pub fn add(&mut self, source: MountSource, mount: RouteMount) -> Result<(), RouteConflict> {
        if let Some((existing_source, _)) = self.routes.get(&mount.path) {
            return Err(RouteConflict {
                path: mount.path.clone(),
                first: existing_source.clone(),
                second: source,
            });
        }
        self.routes.insert(mount.path.clone(), (source, mount));
        Ok(())
    }

    /// Resolve a batch of (source, mounts) into a conflict-free table, or the
    /// first conflict. This is what the Composer calls at boot.
    pub fn resolve(
        sources: impl IntoIterator<Item = (MountSource, Vec<RouteMount>)>,
    ) -> Result<RouteTable, RouteConflict> {
        let mut table = RouteTable::new();
        for (source, mounts) in sources {
            for mount in mounts {
                table.add(source.clone(), mount)?;
            }
        }
        Ok(table)
    }

    pub fn contains(&self, path: &RoutePath) -> bool {
        self.routes.contains_key(path)
    }

    pub fn len(&self) -> usize {
        self.routes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Iterate resolved (path, domain) — what the Composer turns into compositions.
    pub fn mounts(&self) -> impl Iterator<Item = &RouteMount> {
        self.routes.values().map(|(_, m)| m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::targets::TrafficKind;

    fn mount(path: &str, traffic_kind: TrafficKind) -> RouteMount {
        use crate::domain::provider::RouteMatch;
        RouteMount { path: RoutePath::new(path), traffic_kind, match_kind: RouteMatch::Exact }
    }

    #[test]
    fn distinct_paths_resolve_cleanly() {
        let table = RouteTable::resolve([
            (MountSource::provider("provider-a"), vec![mount("/v1/llm", TrafficKind::LlmCall)]),
            (MountSource::provider("provider-b"), vec![mount("/v1/mcp", TrafficKind::ToolCall)]),
        ])
        .expect("no conflict");
        assert_eq!(table.len(), 2);
        assert!(table.contains(&RoutePath::new("/v1/llm")));
        assert!(table.contains(&RoutePath::new("/v1/mcp")));
    }

    #[test]
    fn two_providers_same_path_is_a_conflict() {
        let err = RouteTable::resolve([
            (MountSource::provider("provider-a"), vec![mount("/v1/llm", TrafficKind::LlmCall)]),
            (MountSource::provider("provider-c"), vec![mount("/v1/llm", TrafficKind::LlmCall)]),
        ])
        .expect_err("must conflict");
        assert_eq!(err.path.as_str(), "/v1/llm");
        assert_eq!(err.first, MountSource::provider("provider-a"));
        assert_eq!(err.second, MountSource::provider("provider-c"));
    }

    #[test]
    fn provider_vs_control_layer_conflict_is_caught() {
        // A control-plane plugin mounting a path a Provider already claimed.
        let err = RouteTable::resolve([
            (MountSource::provider("provider-a"), vec![mount("/v1/llm", TrafficKind::LlmCall)]),
            (MountSource::layer("admin-api"), vec![mount("/v1/llm", TrafficKind::LlmCall)]),
        ])
        .expect_err("must conflict across source kinds");
        assert!(err.to_string().contains("provider:provider-a"));
        assert!(err.to_string().contains("layer:admin-api"));
    }

    #[test]
    fn empty_resolves_to_empty_surface() {
        let table = RouteTable::resolve(std::iter::empty()).unwrap();
        assert!(table.is_empty(), "no sources → no routes (F4)");
    }
}

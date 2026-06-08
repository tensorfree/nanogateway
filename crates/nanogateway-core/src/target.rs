/// What a rate-limit rule meters against.
///
/// One variant per "kind" of request the gateway handles. LLM is the only
/// variant today; MCP tools, embeddings, and others slot in alongside it
/// without renaming the LLM subtree or shifting existing storage keys.
///
/// Each variant owns the path fragment it injects into a bucket key. The
/// fragment is fixed at the root (`kind_str`) and may extend with the
/// variant's runtime dimensions (provider / model / etc.) as the bucket-set
/// walker descends. See [`crate::Resource::is_valid_for`] for the
/// (Resource, Target) compatibility matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An LLM request handed to one upstream provider, optionally for a
    /// specific model. `model` is `None` when the request doesn't carry a
    /// resolvable model identifier (e.g. a route the gateway proxies without
    /// inspecting the body).
    Llm {
        provider: String,
        model: Option<String>,
    },
    // Future variants slot in here. Each gets a fresh `kind_str()` value;
    // no existing variant's keys shift.
    /// Stub used by core's own tests to exercise the `(Resource, Target)`
    /// rejection arms before a real non-LLM target ships. `#[cfg(test)]`
    /// means downstream crates never see this variant, so their `match`
    /// statements on `Target` stay exhaustive without a TestStub arm.
    #[cfg(test)]
    #[doc(hidden)]
    TestStub,
}

impl Target {
    /// Stable kind prefix used as the first path segment after the tier.
    /// The kind segment is always present — never elided — so that future
    /// variants don't collide with the LLM subtree.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Target::Llm { .. } => "inference",
            #[cfg(test)]
            Target::TestStub => "test_stub",
        }
    }
}

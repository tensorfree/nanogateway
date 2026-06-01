use nanogateway_config::SpecialRouteKind;

use crate::identity::IDENTITY;
use crate::translator::Translator;

/// Compile-time translator registry.
///
/// v1 rule: the only pair that resolves is `(K, K)` — the [`Identity`]
/// passthrough that also absorbs today's model-rewrite step. Cross-schema
/// pairs return `None`; the dispatcher records the miss in the routing
/// entry's failed-attempts buffer and lets the fallback walker advance
/// to the next leaf (a sibling may be compatible). New direct
/// translators (added in a future PR) plug in by adding match arms here.
///
/// The choice of a hardcoded match over `inventory`-style auto-registration
/// is deliberate: with one entry today, the bookkeeping cost of compile-time
/// collection isn't justified. Swap to a richer mechanism when the matrix
/// crosses ~3 entries.
pub fn resolve(
    kind_in: SpecialRouteKind,
    kind_out: SpecialRouteKind,
) -> Option<&'static dyn Translator> {
    if kind_in == kind_out {
        Some(&IDENTITY)
    } else {
        None
    }
}

use nanogateway_config::SpecialRouteKind;

use crate::translator::Translator;

/// The translation decision for one attempt: the resolved translator
/// plus the inbound and outbound schema kinds it operates on.
///
/// Constructed atomically by the dispatcher when it picks a leaf
/// ([`crate::resolve`] returns `Some` for the `(kind_in, kind_out)`
/// pair). Carried as `Option<Translation>` on the attempt structs so
/// the proxy surface — which forwards verbatim, with no translator at
/// all — can hold `None` cleanly. Factoring these three fields together
/// makes it impossible to construct an inconsistent state (e.g. a
/// translator with no kinds, or kinds with no translator).
pub struct Translation {
    pub translator: &'static dyn Translator,
    pub kind_in: SpecialRouteKind,
    pub kind_out: SpecialRouteKind,
}

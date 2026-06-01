use std::ops::Range;

use nanogateway_config::SpecialRouteKind;

/// Per-attempt context handed to every [`Translator`](crate::Translator)
/// method.
///
/// Carries the bare minimum the v1 `Identity` impl needs to do today's
/// model-rewrite work:
///
/// - `kind_in` / `kind_out` — the inbound URL's schema kind and the resolved
///   provider route's kind. Equal under Identity; differ for cross-schema
///   translators.
/// - `model` — the target model string the leaf resolved to. For body-based
///   `kind_in` schemas this is what gets spliced into the `"model"` field;
///   for URL-based schemas it's what replaces the captured URL segment.
/// - `url_model_range` — for URL-based `kind_in` schemas, the byte range the
///   gateway-route regex captured for the model token within the inbound
///   URL path. `None` for body-based schemas.
#[derive(Debug)]
pub struct TranslateCtx<'a> {
    pub kind_in: SpecialRouteKind,
    pub kind_out: SpecialRouteKind,
    pub model: &'a str,
    pub url_model_range: Option<Range<usize>>,
}

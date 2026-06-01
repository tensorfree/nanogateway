//! Registry contract: identity-only resolution. Pin the rule so a future
//! PR that adds a real translator can't accidentally widen the cross-
//! schema surface without also updating these expectations.

use nanogateway_config::SpecialRouteKind;
use nanogateway_translate::resolve;

const ALL_KINDS: &[SpecialRouteKind] = &[
    SpecialRouteKind::AnthropicV1Messages,
    SpecialRouteKind::AwsBedrockConverse,
    SpecialRouteKind::AwsBedrockConverseStream,
    SpecialRouteKind::AwsBedrockInvokeModel,
    SpecialRouteKind::AwsBedrockInvokeModelWithResponseStream,
    SpecialRouteKind::GcpVertexV1ModelsGenerateContent,
    SpecialRouteKind::GcpVertexV1ModelsStreamGenerateContent,
    SpecialRouteKind::GoogleV1betaModelsGenerateContent,
    SpecialRouteKind::GoogleV1betaModelsStreamGenerateContent,
    SpecialRouteKind::OpenaiV1ChatCompletions,
    SpecialRouteKind::OpenaiV1Embeddings,
    SpecialRouteKind::OpenaiV1Responses,
];

#[test]
fn identity_resolves_for_every_kind() {
    for &k in ALL_KINDS {
        assert!(
            resolve(k, k).is_some(),
            "Identity must resolve for kind={}",
            k.as_str()
        );
    }
}

#[test]
fn cross_kind_pairs_do_not_resolve() {
    // Quadratic over the kind list — small (12 × 12) and stays as a
    // backstop: if a follow-up PR adds a direct translator, the matching
    // entry here MUST be relaxed to `is_some()` deliberately.
    for &kin in ALL_KINDS {
        for &kout in ALL_KINDS {
            if kin == kout {
                continue;
            }
            assert!(
                resolve(kin, kout).is_none(),
                "no translator should resolve for ({}, {}) yet — update this test if you \
                 just landed a direct translator",
                kin.as_str(),
                kout.as_str(),
            );
        }
    }
}

use thiserror::Error;

/// Errors a [`Translator`](crate::Translator) impl may raise.
///
/// The variants are intentionally coarse: the gateway turns any
/// `TranslateError` into a single error variant for the client, and impls
/// embed the schema-specific detail in the `String` payloads. Adding a new
/// variant means the gateway has to grow a new mapping in
/// `nanogateway::error`, so prefer reusing one of these three.
#[derive(Debug, Error)]
pub enum TranslateError {
    /// The inbound request body did not match the expected `kind_in` shape.
    #[error("translation failed: request shape: {0}")]
    RequestShape(String),

    /// The upstream 2xx response did not match the expected `kind_out` shape.
    #[error("translation failed: response shape: {0}")]
    ResponseShape(String),

    /// A required JSON field is missing.
    #[error("translation failed: missing field `{0}`")]
    MissingField(&'static str),
}

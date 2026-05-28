//! Transport — how bytes physically move. The axis a *proxy* needs and the
//! only one a passthrough needs at all.
//!
//! FINDING F2: "Wire Format" in `targets.md` conflated three axes. This is the
//! first — Transport — split out as first-class. The proxy never interprets
//! frames; it relays them. To relay correctly it needs exactly two things:
//! the *shape* (is there a stream, on which side?) and the *framing* (how to
//! chop the byte stream into relayable frames).
//!
//! ## Why gRPC is here (it's the forcing function)
//!
//! We don't *need* gRPC. We include it because a second fundamentally-different
//! transport forces the abstraction to be honest. With only HTTP we'd bake
//! HTTP-isms into "Transport" without noticing. The shape that survives BOTH
//! HTTP and gRPC bidi is the true one.
//!
//! | Transport            | client side | server side | streaming? |
//! |----------------------|-------------|-------------|------------|
//! | HTTP unary           | Simplex     | Simplex     | no         |
//! | HTTP + SSE           | Simplex     | Stream      | response   |
//! | gRPC unary           | Simplex     | Simplex     | no         |
//! | gRPC server-stream   | Simplex     | Stream      | response   |
//! | gRPC bidi            | Stream      | Stream      | BOTH       | ← the forcing case
//! | stdio (MCP)          | Stream      | Stream      | both (JSON-RPC duplex)
//!
//! gRPC bidi is why `Shape` is `(client, server)` and not "optional response
//! stream": SSE-thinking ("the response might stream") fits HTTP but breaks on
//! bidi where the *request* also streams. HTTP+SSE is the degenerate
//! `(Simplex, Stream)` case — same pattern as static-config-as-one-event.

use serde::{Deserialize, Serialize};

/// One side of a transport: a single message, or a stream of frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    Simplex,
    Stream,
}

/// The wire protocol carrying the bytes. The *framing* differs per protocol
/// (HTTP body / SSE event / gRPC length-prefixed message) but the proxy only
/// needs to know how to chop + relay, not interpret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    Http,
    Grpc,
    Stdio,
}

/// A transport = protocol + the (client, server) streaming shape. This is the
/// complete set of facts a proxy needs to relay bytes — no encoding, no domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transport {
    pub protocol: Protocol,
    pub client: Side,
    pub server: Side,
}

impl Transport {
    pub const HTTP_UNARY: Transport =
        Transport { protocol: Protocol::Http, client: Side::Simplex, server: Side::Simplex };
    pub const HTTP_SSE: Transport =
        Transport { protocol: Protocol::Http, client: Side::Simplex, server: Side::Stream };
    pub const GRPC_UNARY: Transport =
        Transport { protocol: Protocol::Grpc, client: Side::Simplex, server: Side::Simplex };
    pub const GRPC_SERVER_STREAM: Transport =
        Transport { protocol: Protocol::Grpc, client: Side::Simplex, server: Side::Stream };
    pub const GRPC_BIDI: Transport =
        Transport { protocol: Protocol::Grpc, client: Side::Stream, server: Side::Stream };
    pub const STDIO: Transport =
        Transport { protocol: Protocol::Stdio, client: Side::Stream, server: Side::Stream };

    /// Does the response stream back? (What a forwarding proxy must branch on:
    /// buffer-and-forward vs tee/relay chunks.) A *Transport* fact — NOT a
    /// property of the response body (FINDING F2).
    pub fn server_streams(&self) -> bool {
        matches!(self.server, Side::Stream)
    }

    /// Does the request stream in? Only gRPC bidi / stdio. The fact HTTP-only
    /// thinking misses.
    pub fn client_streams(&self) -> bool {
        matches!(self.client, Side::Stream)
    }
}

/// Ergonomic config spelling — `transport: http-sse` in YAML maps to the full
/// `(protocol, client, server)` Transport. Config carries the name; the
/// framework expands to the structured shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportKind {
    HttpUnary,
    HttpSse,
    GrpcUnary,
    GrpcServerStream,
    GrpcBidi,
    Stdio,
}

impl TransportKind {
    pub fn expand(self) -> Transport {
        match self {
            TransportKind::HttpUnary => Transport::HTTP_UNARY,
            TransportKind::HttpSse => Transport::HTTP_SSE,
            TransportKind::GrpcUnary => Transport::GRPC_UNARY,
            TransportKind::GrpcServerStream => Transport::GRPC_SERVER_STREAM,
            TransportKind::GrpcBidi => Transport::GRPC_BIDI,
            TransportKind::Stdio => Transport::STDIO,
        }
    }
}

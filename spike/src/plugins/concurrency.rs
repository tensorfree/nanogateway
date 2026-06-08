//! Concurrency — the `concurrency` plugin: a global in-flight cap on the GATEWAY, via the
//! admission seam.
//!
//! This is the admission concern a fire-once `Middleware` cannot express: a **concurrency gauge**
//! must acquire a slot at the door and **hold it across the whole request**, releasing on
//! completion. It implements the core [`AdmissionController`] contract — `serve` runs it before the
//! pipeline and holds the returned slot for the request's lifetime (RAII). At capacity, it rejects
//! **503** before any work.
//!
//! The state is the generic [`Meter`] (one service for every limit): admit = `+1`, reject if the
//! resulting in-flight count exceeds the cap (and back the `+1` out), and the returned slot's `Drop`
//! does the `-1`. The `+1`/`-1` are atomic (the Meter is mutex-guarded), so two concurrent admits
//! can't both slip past the cap.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::core::runtime::admission::{Admit, AdmissionController};
use crate::domain::names::{Reason, StatusCode};
use crate::domain::request::Request;
use crate::meter::{InMemoryMeter, Meter};

/// `[plugins.concurrency]` — the maximum number of requests in flight at once, gateway-wide.
#[derive(Debug, Clone, Deserialize)]
pub struct ConcurrencyConfig {
    pub max: u32,
}

/// The gateway-global in-flight key (admission's concurrency cap protects the gateway, not a scope).
const INFLIGHT: &str = "gateway.inflight";

/// The RAII slot `serve` holds for the request: dropping it releases the in-flight count (`-1`).
struct ConcurrencySlot {
    meter: Arc<dyn Meter>,
}

impl Drop for ConcurrencySlot {
    fn drop(&mut self) {
        self.meter.add(INFLIGHT, -1, None);
    }
}

struct ConcurrencyController {
    meter: Arc<dyn Meter>,
    max: i64,
}

#[async_trait]
impl AdmissionController for ConcurrencyController {
    fn name(&self) -> &'static str {
        "concurrency"
    }

    async fn admit(&self, _request: &Request) -> Admit {
        // Atomic acquire: `+1` and read the resulting in-flight count in one mutex-guarded step.
        let in_flight = self.meter.add(INFLIGHT, 1, None);
        if in_flight > self.max {
            // Over capacity — back out the slot we didn't get, and reject at the door.
            self.meter.add(INFLIGHT, -1, None);
            return Admit::Rejected {
                status: StatusCode(503),
                reason: Reason::new("gateway at capacity (max concurrent requests reached)"),
            };
        }
        // Hand the slot to `serve`; its `Drop` releases the count when the request finishes.
        Admit::Accepted(Some(Box::new(ConcurrencySlot { meter: Arc::clone(&self.meter) })))
    }
}

/// Self-registration (F18). ONE `Meter` per gateway generation, shared across requests (so the
/// in-flight count is global). Content-required: `[plugins.concurrency]` must set `max`.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "concurrency",
        |deps| {
            let cfg: ConcurrencyConfig = deps
                .plugin_config("concurrency")?
                .ok_or_else(|| anyhow::anyhow!("[plugins.concurrency] requires a `max`"))?;
            let meter: Arc<dyn Meter> = Arc::new(InMemoryMeter::new());
            Ok(crate::plugins::PluginParts {
                admission: vec![Arc::new(ConcurrencyController { meter, max: cfg.max as i64 })],
                ..Default::default()
            })
        },
        |cfg| {
            serde_json::to_string(
                &cfg.plugins.get(&crate::domain::names::PluginName::new("concurrency")),
            )
            .unwrap_or_default()
        },
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }

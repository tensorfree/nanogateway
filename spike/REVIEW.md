# Deep review — divergence ledger (fixing all)

Status: ⬜ todo · 🟡 in progress · ✅ done

## Foundational
- ⬜ **D1** — the "real gateway" (main/server) doesn't route through `Gateway::evaluate`; two engine paths, no HTTP server. → make `Gateway` config-driven and the single engine; main builds a `Gateway`.
- ✅ **D2** — the Request never enters `ActionContext` (blocks `func(req)→Action`). → add `request` to context, populate in `evaluate`.
- ✅ **D3** — two `chain` notions: evaluated path (gateway) vs static `resolved_chain` (runner). → runner builds the chain from fired Actions.
- ⬜ **D4** — two scenario formats / two `Expect` shapes. → one format.

## Fix soon
- ✅ **D5** — `Gateway::from_config` panics. → return `Result`; `with_providers` (test sugar) unwraps.
- ⬜ **D6** — providers built twice (resolver + composer route table). → build once.
- ✅ **D7** — terminal Action has two sources (scanned `recorded()` vs `PipelineOutcome`). → one source.
- ⬜ **D8** — `Forward` executes outside the executor (open-execution-plane residual, F33).

## Domain modeling
- ⬜ **D9** — `UnifiedCall.max_tokens: Option<u32>` → `Option<MaxTokens>`.
- ⬜ **D10** — `Message.role: String` → `Role` enum.
- ⬜ **D11** — `ToolInvocation.name: String` → `ToolName`.
- ⬜ **D12** — `SingleResponse.tokens_in/out` duplicate `Usage` → reuse it.

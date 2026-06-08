# Dispatch — executing the decision

[Behavior](behavior.md) is how the gateway *decides* (the Middleware chain produces a terminal
[Action](behavior.md#action)). **Dispatch is how it *executes* that decision** — and it is where
"we are an engine, not a proxy" is either true or it isn't. A proxy has exactly one execution
shape: forward the bytes once. An AI control point needs several — retry to a fallback, run N
candidates and pick the best, race and take the first, fan out for evaluation — and the
non-negotiable property is that **every one of those extra calls is still fully governed.**

## The one rule

> A second upstream call — a fallback, a best-of-N candidate, an LLM judge, a sanitizer's model
> call — is **not** a side request. It re-runs the **whole pipeline** (authorization, credential
> resolution, translation, timeout, usage, cost, audit, recording) for *its own* target. There
> are no naked HTTP calls anywhere in dispatch.

This is the line between mission control and a universal router. Most gateways implement fallback
as `client.post(fallback_url)` — a side call that bypasses governance: the fallback gets no
rate-limit, no credential of its own, no translation, no audit. We refuse that. Because the
decision pass ([`evaluate`](behavior.md#pipeline)) is a *pure function of the request*, re-running
it for a new target is cheap and honest — a monolith can't do this without the side-call hack.

## The execution boundary

Four roles, kept apart:

| Role | Owns |
| --- | --- |
| **Pipeline** ([Behavior](behavior.md)) | *Decides* — produces the terminal Action + any dispatch *plan* |
| **Dispatch kernel** | Runs **one** fully-governed attempt: re-run the pre-effect pipeline for a (possibly forced) target, then perform the effect |
| **Effect executor** | Performs the *effect plan* — single / sequential / fan-out — by driving the kernel; picks the shape from the plan, never from a product name |
| **Delivery plane** | Transforms the chosen answer, streams it to the client, runs the post-effect plane |

The handler stays **boring**: *evaluate → choose effect → execute → deliver*. It branches on the
generic shape of the plan, never on a feature. **New product behavior adds an effect
implementation or a reconciliation strategy — never a special case in the handler.** That rule is
what keeps dispatch from rotting into a pile of `if best_of_n { … } if fallback { … }` branches.

### The dispatch kernel — one governed attempt

The kernel is the shared primitive every execution shape stands on. It does exactly two things:
**(1)** re-run the whole pre-effect pipeline for a target — so authorization, credentials,
translation, and the deadline all re-key on *that* target, not the original; **(2)** if the
decision is to forward, perform the forward (bounded by any in-flight [Deadline](behavior.md#stage)).

Because every strategy reaches the wire only through the kernel, the **transport is just one
effect's tool, not the gateway's spine.** A `Forwarder` (the HTTPS client) is what the
*single-dispatch* effect uses to reach an upstream; it is not a privileged path. Fallback,
best-of-N, and first-of-N are not "more forwarders" — they are the *executor* driving the *same*
kernel one-or-more times. Adding an execution shape never touches the transport.

### Effect kinds — the shapes of execution

The effect kind is *how* the decision is carried out. The set is closed and mechanical (it names
no product feature):

- **Single dispatch** — one governed attempt. The ordinary forward.
- **Sequential dispatch** — attempts in order; on a *retryable* failure, the kernel runs the next
  target. This is **fallback**.
- **Fan-out dispatch** — N attempts concurrently, then **reconcile** the outcomes into one.
- **Shortcut fulfill** — a terminal an effector serves without dialing (a record/replay hit, a
  cache hit).
- **Response transform** — rewrite the answer before delivery (translation re-serializing to the
  client's format; a PII **sanitizer**). Distinct from post-effect: it changes what's *delivered*.
- **Post-effect observe** — read the delivered answer without changing it (usage, cost, audit,
  recording). Structurally **never blocks** (see [Behavior — the Surface discipline](behavior.md)).

### Reconciliation — turning N outcomes into one

When a fan-out produces N candidate outcomes, **reconciliation** decides the served result. Again
mechanical, and again the product names are *configurations* on top:

| Reconciliation | Behavior | Product framing |
| --- | --- | --- |
| **Collect-all** + selector | run all to completion; a selector picks the winner | best-of-N |
| **First-success** (+ cancel losers) | race; the first success wins; cancel the rest | first-of-N / hedge |
| **Quorum** + selector | wait for *k* successes, then select | consensus |
| **All-settled** | keep every outcome | multi-sample eval |

The **selector** is policy a plugin contributes; the engine runs it over the collected answers.
The first-cut selector is deterministic; an **LLM judge** is a selector that issues a *managed
sub-call* — a model dispatch (provider + model + prompt configured like any target) run *through
the kernel*, so the judge call is itself governed and **billed**. The judge is the first instance
of the [managed-agent](tool-governance.md) seam: the engine orchestrates a sub-call; a plugin
never re-enters the engine itself.

## Accounting is honest, including for calls that didn't finish

Multi-call dispatch makes accounting a first-class correctness concern, not an afterthought:

- **Every candidate is billed.** Best-of-N runs the post-effect plane *per candidate*, so N
  candidates produce N usage rows and N costs — the customer asked for N, the bill says N.
- **Cancelled losers are not billed zero — they are billed *unknown*.** When first-of-N cancels a
  loser mid-flight, the provider may already have charged for tokens we'll never see. The audit
  records the candidate as **cancelled**, not as a zero-cost success. The spike is deliberately
  more honest here than gateways that silently drop the loser.
- **Re-dispatch attributes to the target that actually ran.** A fallback that lands on a different
  provider/model bills *that* target (its credential, its rates), because the whole pipeline
  re-ran for it — not the originally-requested one.

## The dispatch trace

Every multi-attempt call emits a generic **dispatch trace** into the audit envelope: per attempt,
the *semantic target* chosen (provider/model), the *concrete upstream* dialed (host/path), and the
*outcome* (completed / failed-with-status / timed-out / cancelled / re-dispatched), plus the final
selection. The decision (which targets, why each ended) is auditable independently of the wire
execution (what each upstream received) — and for fallback/fan-out, both matter.

## Fallback is governed re-dispatch, not a routing pick

[Targets — Scenario 2](targets.md#scenario-2--multi-provider-fallback-same-model) frames fallback
from the **routing** angle: a Choice Policy that *proactively* prefers the first healthy Deployment
(circuit-breaker state, health). That is the **selection** half — deciding which target to *prefer*
before dispatch. Dispatch owns the **reactive** half: when an attempt *fails at dispatch* (a 5xx,
a deadline, a fidelity reject that the target can't express), the executor re-dispatches to the
next target **through the whole governed pipeline**. The two compose — routing picks the order;
dispatch re-runs the pipeline per attempt and accounts for each — and neither is "just try another
URL." A fallback that changed `credential`, `translation`, and `timeout` for the new target proves
it: the second attempt is a *different governed call*, not a retried wire request.

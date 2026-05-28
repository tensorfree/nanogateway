# What's narrow about the current implementation

As `nanogateway` shifts its architectural framing toward mission control for enterprise AI, the current shape is showing where it's narrow. The proxy-first, static architecture works for what it was built for; it's a constraint, not a feature gap, when we try to grow past *single-surface, direct-mechanism-only* traffic — exactly the surfaces an LLM-only proxy attaches to. See [Product → Observability and Control](product.md#observability-and-control--two-independent-concepts) for the framing.

## Core Architectural Issues

### 1. The Monolithic Core & "God Crate" Config
The current architecture forces every new feature to touch the core gateway routing and config loading. `main.rs` and core modules become bottlenecks where every middleware (auth, rate limiting, token counting) must be explicitly hardcoded and wired together.

### 2. Extreme Inflexibility ("One Auth, One Rate Limiter")
The design assumes a static, global pipeline. You are largely restricted to a single authentication scheme or a single global rate limiter. Enterprise workloads, however, require extreme composability: chaining multiple auth providers, applying tenant-specific rate limits, or injecting custom PII redaction middlewares per workspace.

### 3. High Merge Conflict Churn
A clear signal of bad design is the organizational friction it causes. Because all features must modify the same core routing and initialization files, parallel development by different teams results in constant merge conflicts. Every new capability competes for the same lines of code in `main.rs`.

### 4. Poor Testability & Lack of Mocking
Testing the gateway currently requires spinning up actual network dependencies, subprocesses, or real infrastructure (like Postgres or Redis). Because middlewares are hardcoded Axum layers deeply coupled to global state, developers cannot easily write isolated, in-process unit tests without hitting HTTP clients or databases.

### 5. Global State & Connection Pools
Dependencies like connection pools (Postgres, Valkey) are bound globally. This undermines the ability to have strong multi-tenant isolation, dynamic routing, or hot-reloading of configurations without restarting the entire gateway.

---

## Moving Forward

To align with the v3 abstractions (where behavior is determined by policies, targets, and auth chains), the gateway must shift from a **static proxy** to a **dynamic pipeline**. This requires an extensibility seam that decouples the core request lifecycle from the features operating on it.

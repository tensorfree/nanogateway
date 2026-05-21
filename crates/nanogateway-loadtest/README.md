# nanogateway-loadtest

In-process load testing harness for nanogateway, packaged as a single Criterion
bench so CI can drive it with `cargo bench`.

## Pieces

- `src/mock.rs` — in-process axum mock OpenAI upstream. Self-times each handler
  invocation and echoes the elapsed time in the `x-mock-elapsed-us` response
  header.
- `src/hammer.rs` — concurrent HDR-histogram-backed load tester. Spawns N
  Tokio tasks (default 10 000), each in a hot loop. Reports per-request
  percentiles and derives gateway *overhead* by subtracting mock-side elapsed
  time from end-to-end latency.
- `benches/overhead.rs` — Criterion bench that spawns the mock in-process and
  drives the hammer at three concurrency levels (100 / 1 000 / 10 000).

## Run

```bash
# Baseline (no gateway in path): hammer hits the in-process mock directly.
cargo bench -p nanogateway-loadtest --bench overhead
```

## Run against a gateway

The bench is agnostic to gateway configuration. The operator (or CI workflow)
starts the gateway with whatever config is being measured, points its upstream
at the mock URL the bench emits to stderr, and exports `GATEWAY_URL`:

```bash
# 1. Start the bench in baseline mode briefly to discover a mock URL — or
#    pre-provision the mock on a known port via a one-line helper binary
#    (TBD). For now, the bench prints the mock URL at start.
#
# 2. Start the gateway with the desired config, upstream pointing at the mock.
#
# 3. Re-run the bench with GATEWAY_URL set:
GATEWAY_URL=http://127.0.0.1:3000/v1/chat/completions \
    cargo bench -p nanogateway-loadtest --bench overhead
```

For CI, the cleanest pattern is a workflow step that starts the gateway as a
background service (with upstream = a fixed mock port spawned in a sibling
step) before running `cargo bench`. See `.github/workflows/benchmark.yml`
(when added) for the orchestration.

## Output

Criterion emits per-benchmark mean / std-dev to stdout in its usual format.
The bench also emits one `eprintln!` line per Criterion iteration with the
detail Criterion's measurement model can't capture: per-request percentiles
(p50/p99 end-to-end, p99/p99.9 gateway overhead) and observed throughput.

Example stderr line:

```
  c=10000 ok=4823671 err=0 rps=964734 p50_e2e=8μs p99_e2e=42μs \
    p99_overhead=15μs p99.9_overhead=210μs
```

## CI integration (planned)

To match the durable repo's pattern, the next step is a
`.github/workflows/benchmark.yml` that runs:

```bash
cargo bench -p nanogateway-loadtest --bench overhead -- --output-format bencher | tee output.txt
```

then feeds `output.txt` through
[`benchmark-action/github-action-benchmark@v1`](https://github.com/benchmark-action/github-action-benchmark)
to publish a chart to the `gh-pages` branch. Only on push to `main`.

## Acceptance for issue #310

The three acceptance criteria map to invocations of this bench:

1. **<1ms p99 overhead on mocked OpenAI** — run baseline; check `p99_overhead`
   stderr line is `< 1000`.
2. **Sleep-passthrough at high throughput** — modify `MockConfig::sleep` to
   1s (or pass through env), run; `p50_e2e` and `p99_e2e` should land at
   `1 000 000 + ε μs`.
3. **HTTPS variants** — TBD; requires the mock to terminate TLS, currently
   plaintext only.

# The tour

A progressive walkthrough of the v3-architecture spike. Each chapter adds **one
plugin** to the *same* engine and proves it — the gateway you boot in `main` is
the gateway the tests drive. Each chapter is in two parts: **Part 1** is the
*what* (features + concepts you can use without reading code); **Part 2** is the
*how* (the mechanism, mapped back to the [design docs](../../design/abstractions-v3/README.md)).

| # | Chapter | The plugin | The idea |
| --- | --- | --- | --- |
| 1 | [Passthrough](01-passthrough.md) | `relay` | Front your provider in one line; validate the gateway's decision before you ship; record/replay real calls in CI. |
| 2 | [Auth](02-auth.md) | `auth` | Know who is calling — a CEL rule `request → Identity`, attachable globally or per-provider, with the chain itself going dynamic (`any`/`all`). |

*Next: credentials — the gateway holds the upstream key so the caller never sends
it.*

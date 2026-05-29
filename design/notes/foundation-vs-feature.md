# Two strategies: foundation-first vs feature-first

The choice behind the v3 spike, drawn as one picture.

```
  value delivered
  (cumulative use cases shipped)
       ▲
       │                                                ●   Foundation-first
       │                                           ●●●      (the v3 spike's bet)
       │                                       ●●●
       │                                   ●●●          every new use case is a
       │                               ●●●              small ADDITIVE change —
       │   Feature-first           ●●●                  the curve keeps rising
       │            ○○○○○○○○○○○○○●○○○○○○○○○○○○○○○○○○○○○   ← plateau → "halt":
       │         ○○○          ●●●                          each new, different
       │       ○○○         ●●●   ✕ crossover               use case fights the
       │     ○○○        ●●●                                base → refactor,
       │   ○○○       ●●●                                   refactor, refactor
       │  ○○      ●●●
       │ ○○    ●●●      ↑ slow start: heavy foundation work,
       │○○  ●●●            little visible output (spikes, iteration, RFCs)
       └●●────────────────────────────────────────────────▶ time
         early                                        later

   ○ = feature-first      ● = foundation-first      ✕ = crossover
```

## Feature-first (where nanogateway is today)

Expose gateway features fast on a thin base. **Fast early wins** — you ship
visible capability almost immediately. But the base wasn't designed for the
*next, different* use case, so each one is retrofitted: special-cases pile up, a
new traffic shape needs the handler rewritten, governance bolts on awkwardly.
Progress **slows toward a halt** — most effort goes into fighting the
architecture (refactor) rather than adding capability.

## Foundation-first (the v3 spike's bet)

Spend the early time on the foundation: get the concepts right, iterate on the
basics, falsify the design by building it (this is what `FINDINGS.md` is). **Slow
at first** — lots of effort, little visible output. But once the foundation
holds, every new use case is a **small additive change** — a new file, a name in
config, never a core edit. The curve keeps rising instead of plateauing.

## The bet

- Before the **crossover**, feature-first looks like it's winning.
- After it, foundation-first pulls away **and keeps accelerating**, because
  "add a feature" stays cheap instead of getting more expensive.

The v3 spike is the deliberate choice to pay the foundation cost now — to land on
the upper curve. The payoff isn't early features; it's that the 50th feature is
as cheap to add as the 5th. *"RFCs that have seen fire."*

//! Per-provider SDK-matrix trial tables. Each module exposes a `trials()`
//! returning the `libtest_mimic::Trial`s for that provider; [`all_trials`]
//! concatenates them into the suite the harness runs.

use libtest_mimic::Trial;

mod anthropic;

/// Every SDK-matrix trial across all providers, in declaration order.
pub fn all_trials() -> Vec<Trial> {
    let mut trials = Vec::new();
    trials.extend(anthropic::trials());
    trials
}

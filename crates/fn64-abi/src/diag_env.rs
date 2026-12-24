//! The one permitted process-environment read site in this crate.
//!
//! Task 2.2 moved every `user`-class knob onto `fn64-shell`'s typed `Knobs`.
//! In this crate that left the audio-priority pair, which the raw-DPC
//! retirement deadline has since made obsolete: no join budget or
//! presentation policy is configurable at all (`task_dispatch` module doc).
//!
//! What remains are the `diagnostic`-class sinks: census counters, task and
//! stream dumps, timing probes, trace switches. They are set by a gate
//! harness or by hand for one investigation and are read nowhere in a shipped
//! configuration. One of them, `FN64_RDP_RETIREMENT_POLICY`, moves guest time;
//! replay stamps and netplay peers bind it.
//!
//! Those are not migrated one-by-one -- there are ~150 of them across five
//! crates, and a flag for each is exactly the speculative surface the cleanup
//! plan forbids. Instead every one of them reads through [`diag_env`], so:
//!
//! - `scripts/lint-hot-path-env.py` can enforce a whole-crate rule ("the only
//!   permitted `env::var`/`var_os` call site in this crate is `diag_env`")
//!   rather than the per-function allowlist it had, which silently covered
//!   nothing outside the ten functions someone remembered to register;
//! - a follow-up task has ONE function to change when the sinks move onto a
//!   typed config, instead of ~150 call sites to find first.
//!
//! This is the seam, not the destination. It deliberately does no parsing,
//! caching or validation: each sink already owns its own (a bounded capacity,
//! an absolute-path rule, a cross-field precondition) with its own tests, and
//! re-deriving those here would put one contract in two places to drift.

/// Read one `diagnostic`-class environment variable.
///
/// Returns `None` when the variable is unset **or not valid Unicode** --
/// a diagnostic sink has no useful response to a mojibake value other than
/// staying off, and the previous call sites were split roughly evenly between
/// `var(..).ok()` and `var_os(..)`, which agreed on exactly that.
///
/// `name` is `&'static str` so every knob name is a literal in the source,
/// which is what `scripts/knob-registry.py` scans to build the `FN64_*`
/// denominator. A computed name would go uncatalogued.
pub(crate) fn diag_env(name: &'static str) -> Option<String> {
    std::env::var(name).ok()
}

/// Whether a `diagnostic`-class variable is set to anything at all.
///
/// The `var_os(..).is_some()` idiom, which several sinks use to mean "set,
/// value irrelevant". Kept as its own function rather than
/// `diag_env(name).is_some()` because the two differ for a non-Unicode value:
/// this one still reports it as set.
pub(crate) fn diag_env_present(name: &'static str) -> bool {
    std::env::var_os(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unset name reads as absent through both entry points.
    ///
    /// The placeholder is deliberately NOT spelled `FN64_*`:
    /// `scripts/knob-registry.py` scans that namespace to build the
    /// runtime denominator, so a test-only name there would have to be
    /// catalogued as a knob that does nothing.
    #[test]
    fn an_unset_name_is_absent() {
        const NAME: &str = "DIAG_ENV_SELF_TEST_UNSET_NOT_A_KNOB";
        assert_eq!(diag_env(NAME), None);
        assert!(!diag_env_present(NAME));
    }
}

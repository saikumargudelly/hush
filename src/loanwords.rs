//! Opt-in, deterministic, native-script loanword tables keyed by language code.
//!
//! Entries must match **raw native-script output from `tinyasr`** before romanization so
//! they work identically whether `romanize_output` is enabled or disabled and avoid
//! romanization collisions.
//!
//! ## Known beta coverage limits
//! - **Stacked suffixes** (e.g., `డిస్కషన్లలో`, `డిస్కషన్లకు`) are not matched by the
//!   single-suffix allowlist. Add common stacked forms observed in real logs (longest-first).
//! - **Changed stems** (e.g., `మీటింగుకి`, where the final virama `్` of `మీటింగ్` becomes
//!   vowel sign `ు`) do not match the base stem and need their own entry in `entries`.
//! - **Override precedence:** romanized user rules (e.g., `"diskashan" = "chat"`) cannot
//!   override a built-in entry because Pass 1 replaces the native-script word first.
//!   Override or disable built-ins using the native-script key (e.g., `"డిస్కషన్" = "డిస్కషన్"`).

pub struct LoanwordTable {
    pub entries: &'static [(&'static str, &'static str)],
    /// Allowed attached case/postposition suffixes (sorted longest-first), matched after
    /// an optional ZWNJ/ZWJ (`\u{200C}` / `\u{200D}`) and ending at a word boundary.
    pub suffixes: &'static [&'static str],
}

/// Telugu (`te`) single-suffix allowlist, sorted longest-first so e.g. `లోనే` matches before `లో`.
const TELUGU_SUFFIXES: &[&str] = &[
    "గురించి",
    "ద్వారా",
    "లోపల",
    "నుండి",
    "నుంచి",
    "కోసం",
    "తోనే",
    "లోనే",
    "వల్ల",
    "లో",
    "కి",
    "కు",
    "తో",
    "ని",
    "ను",
    "పై",
    "గా",
    "లు",
    "ల",
];

/// Telugu (`te`) native-script English loanword entries observed in real `tinyasr` output.
///
/// Only add spellings verified from `HUSH_DIAG=1` raw `asr pass=1` logs (or recorded clips
/// run through `bench_asr`).
const TELUGU_ENTRIES: &[(&str, &str)] = &[("డిస్కషన్", "discussion")];

const TELUGU_TABLE: LoanwordTable = LoanwordTable {
    entries: TELUGU_ENTRIES,
    suffixes: TELUGU_SUFFIXES,
};

/// Return the built-in native-script loanword table for a language code, if available.
pub fn table_for_language(code: &str) -> Option<&'static LoanwordTable> {
    let primary = code.split(['-', '_']).next().unwrap_or("");
    if primary.eq_ignore_ascii_case("te") {
        Some(&TELUGU_TABLE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn telugu_table_has_valid_unique_entries_and_longest_first_suffixes() {
        let table = table_for_language("te").expect("te table must exist");
        let mut seen = BTreeSet::new();
        for &(key, val) in table.entries {
            assert!(!key.is_empty() && key == key.trim(), "bad key: {key:?}");
            assert!(!val.is_empty() && val == val.trim(), "bad val: {val:?}");
            assert!(seen.insert(key), "duplicate key: {key:?}");
        }
        // Suffixes must never be empty, duplicated, or place a shorter prefix before a longer match.
        let mut seen_suffix = BTreeSet::new();
        for (i, &s) in table.suffixes.iter().enumerate() {
            assert!(!s.is_empty(), "empty suffix");
            assert!(seen_suffix.insert(s), "duplicate suffix: {s:?}");
            for &earlier in &table.suffixes[..i] {
                assert!(
                    !s.starts_with(earlier),
                    "shorter prefix suffix {earlier:?} precedes longer {s:?}"
                );
            }
        }
        assert!(table_for_language("te-IN").is_some());
        assert!(table_for_language("en").is_none());
        assert!(table_for_language("ru").is_none());
        assert!(table_for_language("ja").is_none());
        assert!(table_for_language("ko").is_none());
        assert!(table_for_language("el").is_none());
    }
}

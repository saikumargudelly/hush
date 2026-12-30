use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aho_corasick::{AhoCorasick, Input, MatchKind};
use regex::{Regex, RegexSet};
use serde::Deserialize;

use crate::loanwords;
use crate::models_manifest::app_support_dir;
use crate::romanize::{has_romanizable_chars, romanize_text};

const STARTER_DICTIONARY: &str = r#"# Hush Personal Dictionary, Fillers & Regex Rules
# Automatically reloads on your next dictation after saving (no restart needed).
#
# fillers = ["um", "uh", "erm", "hmm"]
#
# [replacements]
# Global replacements match both native/raw output and post-romanization text.
# "typewarker" = "TypeWorker"
# "TNSRSR" = "tinyasr"
# "makeois" = "macOS"
# "get up" = "GitHub"
# "sha" = "SHA-256"
#
# [lang.te.replacements]
# Language-scoped rules take precedence over global rules and built-in loanwords.
# To override or disable a built-in loanword, use its native-script key:
# "డిస్కషన్" = "డిస్కషన్"
#
# [[regex]]
# pattern = '\b(\d+)\.O\.O\b'
# replace = "$1.0.0"
#
# [[regex]]
# pattern = '\b([1-9]|1[0-2])([0-5]\d)\s*(AM|PM|am|pm)\b'
# replace = "$1:$2 $3"
"#;

const DEFAULT_FILLERS: &[&str] = &["um", "uh", "erm", "hmm"];
const ENGLISH_ALLOWED_REPEATS: &[&str] = &["bye", "had", "no", "really", "so", "that", "very"];
const SPOKEN_COMMANDS: &[(&str, &str)] = &[("new paragraph", "\n\n"), ("new line", "\n")];

const CHAT_BUNDLE_IDS: &[&str] = &[
    "com.tinyspeck.slackmacgap",
    "com.apple.mobilesms",
    "net.whatsapp.whatsapp",
    "desktop.whatsapp",
    "com.hnc.discord",
    "ru.keepcoder.telegram",
    "org.telegram.desktop",
];

const IDE_OR_TERMINAL_BUNDLE_IDS: &[&str] = &[
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "dev.warp.warp-stable",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "io.alacritty",
    "com.github.wez.wezterm",
    "co.zeit.hyper",
    // Tabby's official electron-builder.yml appId is `org.tabby`; keep `dev.tabby` for legacy builds.
    "org.tabby",
    "dev.tabby",
    "com.microsoft.vscode",
    "com.microsoft.vscodeinsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92",
    "com.exafunction.windsurf",
    "dev.zed.zed",
    "dev.zed.zed-preview",
    "com.apple.dt.xcode",
    "com.sublimetext.4",
    "com.sublimetext.3",
    "com.panic.nova",
    "com.google.antigravity",
];

#[derive(Debug, Default, Deserialize)]
struct RawLangRules {
    #[serde(default)]
    replacements: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default = "default_fillers")]
    fillers: Vec<String>,
    #[serde(default)]
    replacements: BTreeMap<String, String>,
    #[serde(default)]
    lang: BTreeMap<String, RawLangRules>,
    #[serde(default)]
    vocab: Vec<String>,
    #[serde(default)]
    regex: Vec<RawRegexRule>,
}

#[derive(Debug, Deserialize)]
struct RawRegexRule {
    pattern: String,
    replace: String,
}

fn default_fillers() -> Vec<String> {
    DEFAULT_FILLERS.iter().map(|s| (*s).to_string()).collect()
}

enum RuleAction {
    Replacement { text: String, allow_suffix: bool },
    Filler,
    Command(&'static str),
}

struct CompiledMatcher {
    matcher: Option<AhoCorasick>,
    actions: Vec<RuleAction>,
}

struct CachedMatchers {
    lang_code: Option<String>,
    builtin_loanwords: bool,
    pre: CompiledMatcher,
    post: CompiledMatcher,
    suffixes: &'static [&'static str],
}

struct RegexRule {
    regex: Regex,
    replace: String,
}

/// Precompiled text post-processor:
/// - Pass 1 (pre-romanization): one `AhoCorasick` (`ascii_case_insensitive`, `LeftmostLongest`)
///   scan for user language/global replacements, opt-in native-script built-in loanwords
///   (with suffix allowlist), fillers, and spoken commands.
/// - Optional Tier-1 romanization on non-replacement segments only.
/// - Pass 2 (post-romanization): user language/global replacements on non-replacement segments
///   only (zero chaining/cycles).
/// - Quote/auto-punctuation cleanup.
/// - Pass 3: `RegexSet` fast gate running only matching `[[regex]]` rules.
pub struct PostProcessor {
    raw_fillers: Vec<String>,
    raw_replacements: BTreeMap<String, String>,
    raw_lang_replacements: BTreeMap<String, BTreeMap<String, String>>,
    vocab_map: HashMap<String, String>,
    vocab_max_tokens: usize,
    regex_set: RegexSet,
    regex_rules: Vec<RegexRule>,
    replacement_count: usize,
    source_path: Option<PathBuf>,
    last_modified: Option<SystemTime>,
    cached: Option<CachedMatchers>,
    scratch: String,
}

impl Default for PostProcessor {
    fn default() -> Self {
        Self::from_parts(
            &default_fillers(),
            BTreeMap::new(),
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("default PostProcessor rules must compile")
    }
}

/// Output of `PostProcessor::process_with_meta`, including whether the first
/// non-whitespace token originated from a dictionary/loanword/vocab/regex replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedText {
    pub text: String,
    pub leading_is_replacement: bool,
}

impl PostProcessor {
    /// Load and compile `dictionary.toml`, returning any parse/compile error so callers
    /// can surface a non-blocking warning instead of failing silently at startup.
    pub fn load_with_status(path: impl AsRef<Path>) -> (Self, Option<String>) {
        let path = path.as_ref();
        let mtime = fs::metadata(path).and_then(|m| m.modified()).ok();
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return (Self::default_with_source(path, None), None);
            }
            Err(err) => {
                let msg = format!("read {}: {err}", path.display());
                return (Self::default_with_source(path, mtime), Some(msg));
            }
        };
        match Self::from_toml(&text) {
            Ok(mut proc) => {
                proc.source_path = Some(path.to_path_buf());
                proc.last_modified = mtime;
                (proc, None)
            }
            Err(err) => (
                Self::default_with_source(path, mtime),
                Some(format!("{}: {err}", path.display())),
            ),
        }
    }

    /// Load and compile `dictionary.toml`, falling back to defaults if missing or invalid.
    #[cfg(test)]
    pub fn load(path: impl AsRef<Path>) -> Self {
        let (proc, err) = Self::load_with_status(path);
        if let Some(err) = err {
            eprintln!("[hush-postproc] failed to load: {err}");
        }
        proc
    }

    fn default_with_source(path: &Path, mtime: Option<SystemTime>) -> Self {
        Self {
            source_path: Some(path.to_path_buf()),
            last_modified: mtime,
            ..Self::default()
        }
    }

    /// Check `dictionary.toml` `mtime` and recompile if changed.
    /// Returns `Ok(true)` if reloaded, `Ok(false)` if unchanged, or `Err(msg)` if invalid
    /// (preserving the previous valid rules and recording the failing `mtime`).
    pub fn reload_if_changed(&mut self) -> Result<bool, String> {
        let Some(path) = self.source_path.clone() else {
            return Ok(false);
        };
        let current_mtime = match fs::metadata(&path) {
            Ok(meta) => meta.modified().ok(),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if self.last_modified.is_none() {
                    return Ok(false);
                }
                *self = Self::default_with_source(&path, None);
                return Ok(true);
            }
            Err(err) => return Err(format!("stat {}: {err}", path.display())),
        };
        if current_mtime == self.last_modified {
            return Ok(false);
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                self.last_modified = current_mtime;
                return Err(format!("read {}: {err}", path.display()));
            }
        };
        match Self::from_toml(&text) {
            Ok(mut fresh) => {
                fresh.source_path = Some(path);
                fresh.last_modified = current_mtime;
                *self = fresh;
                Ok(true)
            }
            Err(err) => {
                // Keep previous valid rules active, but advance mtime so we don't repeat
                // the same error on every dictation until the user edits the file again.
                self.last_modified = current_mtime;
                Err(format!("{}: {err}", path.display()))
            }
        }
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        let raw: RawConfig =
            toml::from_str(text).map_err(|e| format!("parse dictionary.toml: {e}"))?;
        let lang_replacements = raw
            .lang
            .into_iter()
            .map(|(code, rules)| (code.to_ascii_lowercase(), rules.replacements))
            .collect();
        Self::from_parts(
            &raw.fillers,
            raw.replacements,
            lang_replacements,
            raw.vocab,
            raw.regex,
        )
    }

    fn from_parts(
        fillers: &[String],
        replacements: BTreeMap<String, String>,
        lang_replacements: BTreeMap<String, BTreeMap<String, String>>,
        vocab_terms: Vec<String>,
        regex_defs: Vec<RawRegexRule>,
    ) -> Result<Self, String> {
        let replacement_count = replacements.keys().filter(|k| !k.trim().is_empty()).count()
            + lang_replacements
                .values()
                .flat_map(|m| m.keys())
                .filter(|k| !k.trim().is_empty())
                .count();

        let mut vocab_map = HashMap::new();
        let mut vocab_max_tokens = 1usize;
        for term in vocab_terms {
            let trimmed = term.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = normalize_vocab_key(trimmed);
            if key.is_empty() {
                continue;
            }
            let token_count = trimmed.split_whitespace().count().max(1);
            // Cap window expansion so multi-word exact matches stay bounded in O(N).
            vocab_max_tokens = vocab_max_tokens.max(token_count.max(3)).min(6);
            vocab_map.insert(key, trimmed.to_string());
        }

        let mut regex_patterns = Vec::with_capacity(regex_defs.len());
        let mut regex_rules = Vec::with_capacity(regex_defs.len());
        for def in regex_defs {
            let regex = Regex::new(&def.pattern)
                .map_err(|e| format!("compile regex '{}': {e}", def.pattern))?;
            regex_patterns.push(def.pattern);
            regex_rules.push(RegexRule {
                regex,
                replace: def.replace,
            });
        }
        let regex_set =
            RegexSet::new(&regex_patterns).map_err(|e| format!("compile RegexSet: {e}"))?;

        Ok(Self {
            raw_fillers: fillers.to_vec(),
            raw_replacements: replacements,
            raw_lang_replacements: lang_replacements,
            vocab_map,
            vocab_max_tokens,
            regex_set,
            regex_rules,
            replacement_count,
            source_path: None,
            last_modified: None,
            cached: None,
            scratch: String::with_capacity(256),
        })
    }

    fn ensure_matchers(
        &mut self,
        language_code: Option<&str>,
        builtin_loanwords: bool,
    ) -> &CachedMatchers {
        let norm_lang = language_code.map(|c| c.to_ascii_lowercase());
        let needs_rebuild = self
            .cached
            .as_ref()
            .is_none_or(|c| c.lang_code != norm_lang || c.builtin_loanwords != builtin_loanwords);
        if needs_rebuild {
            let table = if builtin_loanwords {
                language_code.and_then(loanwords::table_for_language)
            } else {
                None
            };
            let builtin_keys: BTreeSet<&str> = table
                .map(|t| t.entries.iter().map(|&(k, _)| k).collect())
                .unwrap_or_default();
            let suffixes = table.map_or(&[][..], |t| t.suffixes);

            let mut pre_seen: BTreeSet<String> = BTreeSet::new();
            let mut pre_patterns: Vec<String> = Vec::new();
            let mut pre_actions: Vec<RuleAction> = Vec::new();

            let mut post_seen: BTreeSet<String> = BTreeSet::new();
            let mut post_patterns: Vec<String> = Vec::new();
            let mut post_actions: Vec<RuleAction> = Vec::new();

            let mut insert_user_rule = |raw_key: &str, value: &str| {
                let key = raw_key.trim();
                if key.is_empty() {
                    return;
                }
                let lower = key.to_ascii_lowercase();
                let is_builtin = builtin_keys.contains(key);
                if is_builtin && key == value {
                    // Exact equality on a built-in stem disables it completely (drop from
                    // both matchers and protect nothing so it romanizes identically to off).
                    pre_seen.insert(lower.clone());
                    post_seen.insert(lower);
                    return;
                }
                if pre_seen.insert(lower.clone()) {
                    pre_patterns.push(key.to_string());
                    pre_actions.push(RuleAction::Replacement {
                        text: value.to_string(),
                        allow_suffix: is_builtin,
                    });
                }
                if !is_builtin && post_seen.insert(lower) {
                    post_patterns.push(key.to_string());
                    post_actions.push(RuleAction::Replacement {
                        text: value.to_string(),
                        allow_suffix: false,
                    });
                }
            };

            // Precedence: user lang (exact then primary subtag) > user global > built-in loanwords.
            if let Some(code_lower) = norm_lang.as_deref() {
                if let Some(map) = self.raw_lang_replacements.get(code_lower) {
                    for (k, v) in map {
                        insert_user_rule(k, v);
                    }
                }
                let primary = code_lower.split(['-', '_']).next().unwrap_or("");
                if primary != code_lower
                    && let Some(map) = self.raw_lang_replacements.get(primary)
                {
                    for (k, v) in map {
                        insert_user_rule(k, v);
                    }
                }
            }
            for (k, v) in &self.raw_replacements {
                insert_user_rule(k, v);
            }
            if let Some(t) = table {
                for &(key, val) in t.entries {
                    let lower = key.to_ascii_lowercase();
                    if pre_seen.insert(lower) {
                        pre_patterns.push(key.to_string());
                        pre_actions.push(RuleAction::Replacement {
                            text: val.to_string(),
                            allow_suffix: true,
                        });
                    }
                }
            }

            for raw_filler in &self.raw_fillers {
                let filler = raw_filler.trim();
                if filler.is_empty() {
                    continue;
                }
                let lower = filler.to_ascii_lowercase();
                if pre_seen.insert(lower) {
                    pre_patterns.push(filler.to_string());
                    pre_actions.push(RuleAction::Filler);
                }
            }

            for &(phrase, replacement) in SPOKEN_COMMANDS {
                if pre_seen.insert(phrase.to_string()) {
                    pre_patterns.push(phrase.to_string());
                    pre_actions.push(RuleAction::Command(replacement));
                }
            }

            let pre = CompiledMatcher {
                matcher: (!pre_patterns.is_empty()).then(|| {
                    AhoCorasick::builder()
                        .ascii_case_insensitive(true)
                        .match_kind(MatchKind::LeftmostLongest)
                        .build(&pre_patterns)
                        .expect("validated pre AhoCorasick matcher must build")
                }),
                actions: pre_actions,
            };
            let post = CompiledMatcher {
                matcher: (!post_patterns.is_empty()).then(|| {
                    AhoCorasick::builder()
                        .ascii_case_insensitive(true)
                        .match_kind(MatchKind::LeftmostLongest)
                        .build(&post_patterns)
                        .expect("validated post AhoCorasick matcher must build")
                }),
                actions: post_actions,
            };

            self.cached = Some(CachedMatchers {
                lang_code: norm_lang,
                builtin_loanwords,
                pre,
                post,
                suffixes,
            });
        }
        self.cached.as_ref().expect("matcher cache initialized")
    }

    pub fn has_custom_rules(&self) -> bool {
        self.replacement_count > 0 || !self.regex_rules.is_empty() || !self.vocab_map.is_empty()
    }

    /// Process `text` and return only the resulting string.
    pub fn process(&mut self, text: &str, opts: &PostProcessOptions) -> String {
        self.process_with_meta(text, opts).text
    }

    /// Process `text` through Pass 1 (pre-romanization `AhoCorasick` + inline space/punctuation
    /// cleanup), optional Tier-1 romanization, Pass 2 (post-romanization `AhoCorasick` on
    /// non-replacement spans only), exact normalized `vocab`, quote/auto-punctuation cleanup,
    /// and Pass 3 (`RegexSet` rules), also reporting whether the first non-whitespace token
    /// came from a replacement.
    pub fn process_with_meta(&mut self, text: &str, opts: &PostProcessOptions) -> ProcessedText {
        if text.is_empty() {
            return ProcessedText {
                text: String::new(),
                leading_is_replacement: false,
            };
        }
        let preserve_exact_casing = is_terminal_or_ide(opts.bundle_id.as_deref());
        let remove_stutters =
            opts.remove_fillers && is_english_language(opts.language_code.as_deref());
        self.ensure_matchers(opts.language_code.as_deref(), opts.builtin_loanwords);
        let cached = self.cached.as_ref().expect("matcher cache initialized");
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        let mut repl_ranges: Vec<(usize, usize)> = Vec::new();
        let mut cap_next = false;
        let mut after_filler = false;
        let mut prev_word_range: Option<(usize, usize)> = None;

        if let Some(ac) = &cached.pre.matcher {
            let mut pos = 0usize;
            while pos < text.len()
                && let Some(mat) = ac.find(Input::new(text).span(pos..text.len()))
            {
                let start = mat.start();
                let end = mat.end();
                let action = &cached.pre.actions[mat.pattern().as_usize()];
                let (boundary_ok, resume_pos) = match action {
                    RuleAction::Replacement {
                        allow_suffix: true, ..
                    } => match match_loanword_boundary(text, start, end, cached.suffixes) {
                        Some(next_pos) => (true, next_pos),
                        None => (false, end),
                    },
                    RuleAction::Filler => (is_word_boundary_ok(text, start, end, true), end),
                    RuleAction::Replacement {
                        allow_suffix: false,
                        ..
                    }
                    | RuleAction::Command(_) => (is_word_boundary_ok(text, start, end, false), end),
                };
                if !boundary_ok {
                    // Advance by one scalar so a rejected partial-word match never masks a valid inner one.
                    let next_pos = start + text[start..].chars().next().map_or(1, char::len_utf8);
                    push_unmatched(
                        &mut scratch,
                        &text[pos..next_pos],
                        remove_stutters,
                        &mut cap_next,
                        &mut after_filler,
                        &mut prev_word_range,
                    );
                    pos = next_pos;
                    continue;
                }

                if start > pos {
                    push_unmatched(
                        &mut scratch,
                        &text[pos..start],
                        remove_stutters,
                        &mut cap_next,
                        &mut after_filler,
                        &mut prev_word_range,
                    );
                }

                match action {
                    RuleAction::Filler
                        if opts.remove_fillers
                            && !should_keep_filler(
                                &text[start..end],
                                opts.language_code.as_deref(),
                            ) =>
                    {
                        if scratch.is_empty()
                            && !preserve_exact_casing
                            && text[start..end]
                                .chars()
                                .next()
                                .is_some_and(char::is_uppercase)
                        {
                            cap_next = true;
                        }
                        after_filler = true;
                        prev_word_range = None;
                    }
                    RuleAction::Filler => {
                        push_unmatched(
                            &mut scratch,
                            &text[start..end],
                            false,
                            &mut cap_next,
                            &mut after_filler,
                            &mut prev_word_range,
                        );
                    }
                    RuleAction::Command(repl) => {
                        while scratch.ends_with([' ', '\t', ',', ';', ':']) {
                            scratch.pop();
                        }
                        scratch.push_str(repl);
                        cap_next = false;
                        after_filler = false;
                        prev_word_range = None;
                        pos = skip_command_trailing(text, end);
                        continue;
                    }
                    RuleAction::Replacement { text: repl, .. } => {
                        let source = &text[start..end];
                        let should_cap = !preserve_exact_casing
                            && ((cap_next && is_plain_lowercase(repl))
                                || should_capitalize_replacement(source, repl));
                        cap_next = false;
                        after_filler = false;
                        let repl_start = scratch.len();
                        if should_cap {
                            push_capitalized(&mut scratch, repl);
                        } else {
                            scratch.push_str(repl);
                        }
                        repl_ranges.push((repl_start, scratch.len()));
                        prev_word_range = None;
                    }
                }
                pos = resume_pos;
            }
            if pos < text.len() {
                push_unmatched(
                    &mut scratch,
                    &text[pos..],
                    remove_stutters,
                    &mut cap_next,
                    &mut after_filler,
                    &mut prev_word_range,
                );
            }
        } else {
            push_unmatched(
                &mut scratch,
                text,
                remove_stutters,
                &mut cap_next,
                &mut after_filler,
                &mut prev_word_range,
            );
        }

        while scratch.ends_with(' ') {
            scratch.pop();
        }
        if let Some((_, last_end)) = repl_ranges.last_mut() {
            *last_end = (*last_end).min(scratch.len());
        }

        // Romanize unprotected segments only, then run Pass 2 (post-romanization user rules)
        // on non-replacement segments only so Pass 1 outputs can never chain or cycle.
        let mut post_segments: Vec<(String, bool)> = Vec::new();
        let mut cursor = 0usize;
        let mut vocab_leading_hit: Option<bool> = None;
        let mut push_plain = |dst: &mut Vec<(String, bool)>, seg: &str| {
            let owned = if opts.romanize_output && has_romanizable_chars(seg) {
                romanize_text(seg, opts.language_code.as_deref())
            } else {
                seg.to_string()
            };
            let before_len = dst.len();
            apply_post_replacements(dst, &owned, &cached.post, preserve_exact_casing);
            if !self.vocab_map.is_empty() {
                for (part, protected) in &mut dst[before_len..] {
                    if !*protected {
                        let replaced =
                            apply_exact_vocab(part, &self.vocab_map, self.vocab_max_tokens);
                        if let Some((out, _matched_any, leading_matched)) = replaced {
                            if vocab_leading_hit.is_none()
                                && out.chars().any(|c| !c.is_whitespace())
                            {
                                vocab_leading_hit = Some(leading_matched);
                            }
                            *part = out;
                            if leading_matched {
                                *protected = true;
                            }
                        }
                    }
                }
            }
        };
        for &(start, end) in &repl_ranges {
            if start > cursor {
                push_plain(&mut post_segments, &scratch[cursor..start]);
            }
            if end > start {
                post_segments.push((scratch[start..end].to_string(), true));
            }
            cursor = end.max(cursor);
        }
        if cursor < scratch.len() {
            push_plain(&mut post_segments, &scratch[cursor..]);
        }

        self.scratch = scratch;

        let needs_quote_or_punct = !opts.auto_punctuation
            || post_segments
                .iter()
                .any(|(s, _)| s.contains(['’', '”', '\'', '"']));
        let cleaned = if needs_quote_or_punct {
            let tagged: Vec<(char, bool)> = post_segments
                .iter()
                .flat_map(|(s, prot)| s.chars().map(move |ch| (ch, *prot)))
                .collect();
            clean_quotes_and_auto_punct(&tagged, !opts.auto_punctuation)
        } else {
            let total_len: usize = post_segments.iter().map(|(s, _)| s.len()).sum();
            let mut out = String::with_capacity(total_len);
            for (seg, _) in &post_segments {
                out.push_str(seg);
            }
            out
        };

        let mut leading_is_replacement = post_segments
            .iter()
            .flat_map(|(s, prot)| s.chars().map(move |ch| (ch, *prot)))
            .find(|(ch, _)| !ch.is_whitespace())
            .is_some_and(|(_, prot)| prot)
            || vocab_leading_hit.unwrap_or(false);

        if self.regex_set.is_empty() {
            return ProcessedText {
                text: cleaned,
                leading_is_replacement,
            };
        }
        let matches = self.regex_set.matches(&cleaned);
        if !matches.matched_any() {
            return ProcessedText {
                text: cleaned,
                leading_is_replacement,
            };
        }
        let mut current: Cow<'_, str> = Cow::Owned(cleaned);
        for idx in matches.iter() {
            let rule = &self.regex_rules[idx];
            if !leading_is_replacement
                && let Some(first_idx) = current
                    .char_indices()
                    .find(|&(_, c)| !c.is_whitespace())
                    .map(|(i, _)| i)
                && rule
                    .regex
                    .find_iter(&current)
                    .any(|m| m.start() <= first_idx && m.end() > first_idx)
            {
                leading_is_replacement = true;
            }
            if let Cow::Owned(replaced) = rule.regex.replace_all(&current, rule.replace.as_str()) {
                current = Cow::Owned(replaced);
            }
        }
        ProcessedText {
            text: current.into_owned(),
            leading_is_replacement,
        }
    }
}

/// `~/Library/Application Support/Hush/dictionary.toml`
pub fn dictionary_path() -> PathBuf {
    app_support_dir().join("dictionary.toml")
}

/// Create a commented starter `dictionary.toml` if it does not already exist.
pub fn ensure_dictionary_file() -> PathBuf {
    let path = dictionary_path();
    ensure_dictionary_file_at(&path);
    path
}

fn ensure_dictionary_file_at(path: &Path) {
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, STARTER_DICTIONARY);
}

#[derive(Debug, Clone)]
pub struct PostProcessOptions {
    pub remove_fillers: bool,
    pub romanize_output: bool,
    pub auto_punctuation: bool,
    pub builtin_loanwords: bool,
    pub language_code: Option<String>,
    pub bundle_id: Option<String>,
}

impl Default for PostProcessOptions {
    fn default() -> Self {
        Self {
            remove_fillers: false,
            romanize_output: false,
            auto_punctuation: true,
            builtin_loanwords: false,
            language_code: None,
            bundle_id: None,
        }
    }
}

pub fn is_chat_app(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| {
        let lower = id.to_ascii_lowercase();
        CHAT_BUNDLE_IDS.contains(&lower.as_str())
    })
}

pub fn is_terminal_or_ide(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| {
        let lower = id.to_ascii_lowercase();
        IDE_OR_TERMINAL_BUNDLE_IDS.contains(&lower.as_str()) || lower.starts_with("com.jetbrains.")
    })
}

const NATIVE_EDITOR_BUNDLE_IDS: &[&str] = &[
    "com.apple.textedit",
    "com.apple.notes",
    "com.apple.mail",
    "com.apple.iwork.pages",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewlinePolicy {
    /// Terminals and IDEs: replace newlines with a single space so no command runs.
    ReplaceWithSpace,
    /// Chat apps, browsers, and unlisted apps: emit `Shift+Return`, never plain `Return`.
    ShiftReturn,
    /// Explicit native editor allowlist only: plain `Return` is allowed.
    PlainReturn,
}

pub fn newline_policy(bundle_id: Option<&str>) -> NewlinePolicy {
    if is_terminal_or_ide(bundle_id) {
        return NewlinePolicy::ReplaceWithSpace;
    }
    if bundle_id.is_some_and(|id| {
        let lower = id.to_ascii_lowercase();
        NATIVE_EDITOR_BUNDLE_IDS.contains(&lower.as_str())
    }) {
        return NewlinePolicy::PlainReturn;
    }
    NewlinePolicy::ShiftReturn
}

/// Replace newline runs (`\r\n`, `\n`, `\r`) with a single ASCII space when `policy`
/// is `ReplaceWithSpace`, collapsing adjacent horizontal whitespace around the break.
pub fn apply_newline_policy(text: &str, policy: NewlinePolicy) -> String {
    if policy != NewlinePolicy::ReplaceWithSpace || !text.contains(['\n', '\r']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut saw_newline = false;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            saw_newline = true;
            continue;
        }
        if saw_newline {
            if ch == ' ' || ch == '\t' {
                if out.is_empty() || out.ends_with(' ') || out.ends_with('\t') {
                    continue;
                }
            } else if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\t') {
                out.push(' ');
            }
            saw_newline = false;
        }
        out.push(ch);
    }
    out
}

/// Compute sentence-end state from raw ASR text BEFORE post-processing strips punctuation.
/// Trailing `"..."` (or `'…'`) means continuation (`false`); a single `.`, `?`, `!`, `\n`,
/// or spoken terminator (`question mark`, `exclamation mark`/`point`, `period`, `new line`,
/// `new paragraph`) means sentence end (`true`).
pub fn raw_ended_sentence(raw: &str) -> bool {
    let trimmed = raw.trim_end_matches([' ', '\t', '\r']);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.ends_with("...") || trimmed.ends_with('…') {
        return false;
    }
    if matches!(trimmed.chars().last(), Some('.' | '?' | '!' | '\n')) {
        return true;
    }
    let lower = trimmed
        .trim_end_matches([',', ';', ':'])
        .trim_end()
        .to_ascii_lowercase();
    for phrase in [
        "question mark",
        "exclamation mark",
        "exclamation point",
        "new paragraph",
        "new line",
        "period",
    ] {
        if let Some(prefix) = lower.strip_suffix(phrase) {
            let boundary_ok = prefix.is_empty()
                || prefix
                    .chars()
                    .next_back()
                    .is_some_and(|c| !is_adjacent_word_char(c, false));
            if boundary_ok {
                return true;
            }
        }
    }
    false
}

fn normalize_vocab_key(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_vocab_punct(ch: char) -> bool {
    ch.is_ascii_punctuation() || matches!(ch, '…' | '“' | '”' | '‘' | '’' | '—' | '–')
}

/// Exact normalized matching (case + whitespace / split words only — zero edit distance).
/// Stops window expansion across punctuation so `"tiny, dictate"` never merges into `"TinyDictate"`.
/// Returns `(output, matched_any, matched_first_non_ws)`.
fn apply_exact_vocab(
    text: &str,
    vocab_map: &HashMap<String, String>,
    max_tokens: usize,
) -> Option<(String, bool, bool)> {
    if text.is_empty() || vocab_map.is_empty() {
        return None;
    }
    let first_non_ws_byte = text
        .char_indices()
        .find(|&(_, c)| !c.is_whitespace())
        .map(|(i, _)| i);
    let mut tokens: Vec<(usize, usize)> = Vec::new();
    let mut in_tok = false;
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if in_tok {
                tokens.push((start, idx));
                in_tok = false;
            }
        } else if !in_tok {
            start = idx;
            in_tok = true;
        }
    }
    if in_tok {
        tokens.push((start, text.len()));
    }
    if tokens.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut changed = false;
    let mut leading_matched = false;
    let mut i = 0usize;

    while i < tokens.len() {
        let (tok_start, _) = tokens[i];
        let first_slice = &text[tokens[i].0..tokens[i].1];
        let lead_trim = first_slice
            .char_indices()
            .find(|&(_, c)| !is_vocab_punct(c))
            .map(|(off, _)| off)
            .unwrap_or(first_slice.len());
        let core_start = tok_start + lead_trim;
        if core_start >= tokens[i].1 {
            i += 1;
            continue;
        }

        let mut best: Option<(usize, usize, &str)> = None;
        let mut norm_key = String::new();
        let limit = (i + max_tokens).min(tokens.len());

        for (j, &(j_start, j_end)) in tokens.iter().enumerate().take(limit).skip(i) {
            let slice_start = if j == i { core_start } else { j_start };
            let slice = &text[slice_start..j_end];
            let trail_trim = slice
                .char_indices()
                .rev()
                .find(|&(_, c)| !is_vocab_punct(c))
                .map(|(off, c)| off + c.len_utf8())
                .unwrap_or(0);
            if trail_trim == 0 {
                break;
            }
            let core_part = &slice[..trail_trim];
            let has_leading_punct = j > i && is_vocab_punct(slice.chars().next().unwrap_or(' '));
            if has_leading_punct {
                break;
            }
            norm_key.push_str(&normalize_vocab_key(core_part));
            let core_end = slice_start + trail_trim;
            if let Some(canonical) = vocab_map.get(&norm_key)
                && is_word_boundary_ok(text, core_start, core_end, false)
            {
                best = Some((j, core_end, canonical.as_str()));
            }
            // Do not join across trailing punctuation (e.g., "tiny, dictate").
            if trail_trim < slice.len() {
                break;
            }
        }

        if let Some((end_tok, core_end, canonical)) = best {
            if first_non_ws_byte.is_some_and(|b| core_start <= b && core_end > b) {
                leading_matched = true;
            }
            out.push_str(&text[cursor..core_start]);
            out.push_str(canonical);
            cursor = core_end;
            changed = true;
            i = end_tok + 1;
        } else {
            i += 1;
        }
    }

    if !changed {
        return None;
    }
    out.push_str(&text[cursor..]);
    Some((out, true, leading_matched))
}

/// Apply final whole-dictation formatting (strip trailing period on single-sentence chat messages,
/// and replace newlines with spaces in terminals and IDEs).
pub fn finalize_transcript(full_text: &str, opts: &PostProcessOptions) -> String {
    let base = if is_chat_app(opts.bundle_id.as_deref()) {
        strip_single_sentence_period(full_text)
    } else {
        full_text.to_string()
    };
    apply_newline_policy(&base, newline_policy(opts.bundle_id.as_deref()))
}

fn is_word_boundary_ok(text: &str, start: usize, end: usize, is_filler: bool) -> bool {
    let prev_blocked = text[..start]
        .chars()
        .next_back()
        .is_some_and(|ch| is_adjacent_word_char(ch, is_filler));
    if prev_blocked {
        return false;
    }
    let next_blocked = text[end..]
        .chars()
        .next()
        .is_some_and(|ch| is_adjacent_word_char(ch, is_filler));
    !next_blocked
}

fn is_english_language(language_code: Option<&str>) -> bool {
    language_code.is_some_and(|code| {
        code.eq_ignore_ascii_case("en")
            || code
                .split_once('-')
                .is_some_and(|(primary, _)| primary.eq_ignore_ascii_case("en"))
    })
}

fn is_allowed_english_repeat(word: &str) -> bool {
    ENGLISH_ALLOWED_REPEATS
        .iter()
        .any(|allowed| word.eq_ignore_ascii_case(allowed))
}

fn should_keep_filler(token: &str, language_code: Option<&str>) -> bool {
    token.eq_ignore_ascii_case("um")
        && language_code.is_some_and(|code| {
            let primary = code.split(['-', '_']).next().unwrap_or("");
            primary.eq_ignore_ascii_case("de") || primary.eq_ignore_ascii_case("pt")
        })
}

fn is_indic_word_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{093C}' | '\u{094D}' // Devanagari nukta, virama
            | '\u{09BC}' | '\u{09CD}' // Bengali/Assamese nukta, virama
            | '\u{0A3C}' | '\u{0A4D}' // Gurmukhi nukta, virama
            | '\u{0ABC}' | '\u{0ACD}' // Gujarati nukta, virama
            | '\u{0B3C}' | '\u{0B4D}' // Odia nukta, virama
            | '\u{0BCD}' // Tamil virama (pulli)
            | '\u{0C3C}' | '\u{0C4D}' // Telugu nukta, virama
            | '\u{0CBC}' | '\u{0CCD}' // Kannada nukta, virama
            | '\u{0D3B}' | '\u{0D3C}' | '\u{0D4D}' // Malayalam vertical/circular/standard virama
            | '\u{0DCA}' // Sinhala al-lakuna (virama)
            | '\u{200C}' | '\u{200D}' // ZWNJ, ZWJ
    )
}

fn is_adjacent_word_char(ch: char, is_filler: bool) -> bool {
    if is_filler && matches!(ch, '-' | '\'') {
        return true;
    }
    if ch.is_ascii() {
        ch.is_ascii_alphanumeric() || ch == '_'
    } else {
        ch.is_alphanumeric() || is_indic_word_mark(ch)
    }
}

/// Check whether `text[start..end]` sits at a valid leading boundary and ends either at a
/// normal word boundary or before an optional ZWNJ/ZWJ + allowed attached suffix ending at a
/// word boundary. Returns the resume byte offset (`end + joiner_len` when skipping a joiner).
fn match_loanword_boundary(
    text: &str,
    start: usize,
    end: usize,
    suffixes: &[&str],
) -> Option<usize> {
    if text[..start]
        .chars()
        .next_back()
        .is_some_and(|ch| is_adjacent_word_char(ch, false))
    {
        return None;
    }
    let after = &text[end..];
    if !after
        .chars()
        .next()
        .is_some_and(|ch| is_adjacent_word_char(ch, false))
    {
        return Some(end);
    }
    let skip = after
        .chars()
        .next()
        .filter(|&ch| matches!(ch, '\u{200C}' | '\u{200D}'))
        .map_or(0, char::len_utf8);
    let rest = &after[skip..];
    for suffix in suffixes {
        if let Some(tail) = rest.strip_prefix(suffix)
            && !tail
                .chars()
                .next()
                .is_some_and(|ch| is_adjacent_word_char(ch, false))
        {
            return Some(end + skip);
        }
    }
    None
}

fn apply_post_replacements(
    dst: &mut Vec<(String, bool)>,
    seg: &str,
    post: &CompiledMatcher,
    preserve_exact_casing: bool,
) {
    let Some(ac) = &post.matcher else {
        if !seg.is_empty() {
            dst.push((seg.to_string(), false));
        }
        return;
    };
    let mut pos = 0usize;
    let mut plain_start = 0usize;
    while pos < seg.len()
        && let Some(mat) = ac.find(Input::new(seg).span(pos..seg.len()))
    {
        let start = mat.start();
        let end = mat.end();
        if !is_word_boundary_ok(seg, start, end, false) {
            pos = start + seg[start..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if start > plain_start {
            dst.push((seg[plain_start..start].to_string(), false));
        }
        if let RuleAction::Replacement { text: repl, .. } = &post.actions[mat.pattern().as_usize()]
        {
            let source = &seg[start..end];
            let mut out = String::with_capacity(repl.len());
            if !preserve_exact_casing && should_capitalize_replacement(source, repl) {
                push_capitalized(&mut out, repl);
            } else {
                out.push_str(repl);
            }
            dst.push((out, true));
        }
        pos = end;
        plain_start = end;
    }
    if plain_start < seg.len() {
        dst.push((seg[plain_start..].to_string(), false));
    }
}

fn is_token_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '-')
}

fn is_space_trimmed_punct(ch: char) -> bool {
    matches!(ch, ',' | '.' | '?' | '!' | ';' | ':')
}

fn skip_command_trailing(text: &str, mut pos: usize) -> usize {
    while let Some(ch) = text[pos..].chars().next() {
        if matches!(ch, ' ' | '\t' | ',' | ';' | ':' | '.' | '!' | '?') {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn push_unmatched(
    out: &mut String,
    slice: &str,
    remove_stutters: bool,
    cap_next: &mut bool,
    after_filler: &mut bool,
    prev_word_range: &mut Option<(usize, usize)>,
) {
    let mut i = 0usize;
    while i < slice.len() {
        let ch = slice[i..].chars().next().unwrap();
        if is_token_word_char(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < slice.len() {
                let nc = slice[i..].chars().next().unwrap();
                if is_token_word_char(nc) {
                    i += nc.len_utf8();
                } else {
                    break;
                }
            }
            let word = &slice[start..i];
            let is_stutter = remove_stutters
                && (out.is_empty() || out.ends_with(' '))
                && !is_allowed_english_repeat(word)
                && prev_word_range.is_some_and(|(ps, pe)| eq_case_insensitive(&out[ps..pe], word));
            if is_stutter {
                *after_filler = false;
                continue;
            }
            let out_start = out.len();
            if *cap_next {
                *cap_next = false;
                push_capitalized(out, word);
            } else {
                out.push_str(word);
            }
            *prev_word_range = Some((out_start, out.len()));
            *after_filler = false;
            continue;
        }

        i += ch.len_utf8();
        if ch == ' ' {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
        } else if is_space_trimmed_punct(ch) {
            let is_leading_dot = ch == '.'
                && (out.ends_with(' ') || out.ends_with('\n'))
                && slice[i..]
                    .chars()
                    .next()
                    .is_some_and(|nc| nc.is_ascii_alphanumeric());
            if out.is_empty() && *after_filler && matches!(ch, ',' | ';' | ':') {
                continue;
            }
            if !is_leading_dot {
                while out.ends_with(' ') {
                    out.pop();
                }
            }
            if *after_filler {
                if matches!(ch, '.' | '!' | '?') {
                    while out.ends_with([',', ';', ':']) {
                        out.pop();
                    }
                } else if out.ends_with([',', ';', ':']) {
                    *after_filler = false;
                    continue;
                }
            }
            *after_filler = false;
            out.push(ch);
            *prev_word_range = None;
        } else {
            *prev_word_range = None;
            *cap_next = false;
            *after_filler = false;
            out.push(ch);
        }
    }
}

fn eq_case_insensitive(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

fn push_capitalized(out: &mut String, s: &str) {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return;
    };
    for c in first.to_uppercase() {
        out.push(c);
    }
    out.push_str(chars.as_str());
}

fn is_plain_lowercase(replacement: &str) -> bool {
    replacement.chars().next().is_some_and(char::is_lowercase)
        && !replacement
            .chars()
            .any(|c| c.is_uppercase() || matches!(c, '@' | '/' | '_' | ':' | '.'))
}

fn should_capitalize_replacement(source: &str, replacement: &str) -> bool {
    source.chars().next().is_some_and(char::is_uppercase) && is_plain_lowercase(replacement)
}

fn is_sentence_end_mark(ch: char) -> bool {
    matches!(ch, '.' | '?' | '!' | '…')
}

fn is_word_or_url_neighbor(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/')
}

fn is_word_internal_apostrophe(chars: &[(char, bool)], i: usize) -> bool {
    let prev = i.checked_sub(1).map(|j| chars[j].0);
    let next = chars.get(i + 1).map(|&(c, _)| c);
    prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric)
}

fn is_opening_straight_quote(chars: &[(char, bool)], i: usize) -> bool {
    let prev = i.checked_sub(1).map(|j| chars[j].0);
    let next = chars.get(i + 1).map(|&(c, _)| c);
    let prev_allows_open = prev.is_none_or(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | '[' | '{' | '—' | '–' | '-' | '‘' | '“' | '\'' | '"'
            )
    });
    let next_is_body = next.is_some_and(|c| {
        c.is_alphanumeric() || matches!(c, '(' | '[' | '{' | '\'' | '"' | '‘' | '“')
    });
    prev_allows_open && next_is_body
}

fn should_keep_auto_punct(chars: &[(char, bool)], i: usize) -> bool {
    let (ch, protected) = chars[i];
    if protected {
        return true;
    }
    let prev = i.checked_sub(1).map(|j| chars[j]);
    let next = chars.get(i + 1).copied();
    let prev_c = prev.map(|(c, _)| c);
    let next_c = next.map(|(c, _)| c);
    match ch {
        ',' => {
            prev_c.is_some_and(|c| c.is_ascii_digit()) && next_c.is_some_and(|c| c.is_ascii_digit())
        }
        '.' => {
            // Keep unprotected ellipses / dot runs (e.g. "...", ".."), never merging with a protected replacement dot.
            if prev == Some(('.', false)) || next == Some(('.', false)) {
                return true;
            }
            // Keep leading decimals / dotfiles (e.g. ".5", "-.25", "$.99", ".env").
            if next_c.is_some_and(|c| c.is_ascii_digit())
                && prev_c.is_none_or(|c| {
                    c.is_whitespace() || matches!(c, '(' | '[' | '{' | '-' | '+' | '$')
                })
            {
                return true;
            }
            if next_c.is_some_and(|c| c.is_ascii_alphabetic())
                && prev_c.is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '/'))
            {
                return true;
            }
            // Keep decimals, filenames, URLs, and dotted identifiers.
            prev_c.is_some_and(is_word_or_url_neighbor)
                && next_c.is_some_and(is_word_or_url_neighbor)
        }
        _ => true,
    }
}

fn clean_quotes_and_auto_punct(chars: &[(char, bool)], strip_punct: bool) -> String {
    let mut step_a: Vec<(char, bool)> = Vec::with_capacity(chars.len());
    let mut single_open = 0usize;
    let mut double_open = 0usize;
    let mut ascii_sq_open = 0usize;
    let mut ascii_dq_open = 0usize;
    let mut dropped_close_quote = false;

    for (i, &(ch, protected)) in chars.iter().enumerate() {
        if protected {
            if ch == '‘' {
                single_open += 1;
            } else if ch == '“' {
                double_open += 1;
            } else if ch == '’' && !is_word_internal_apostrophe(chars, i) {
                single_open = single_open.saturating_sub(1);
            } else if ch == '”' {
                double_open = double_open.saturating_sub(1);
            } else if ch == '\'' && !is_word_internal_apostrophe(chars, i) {
                if is_opening_straight_quote(chars, i) {
                    ascii_sq_open += 1;
                } else {
                    ascii_sq_open = ascii_sq_open.saturating_sub(1);
                }
            } else if ch == '"' {
                if is_opening_straight_quote(chars, i) {
                    ascii_dq_open += 1;
                } else {
                    ascii_dq_open = ascii_dq_open.saturating_sub(1);
                }
            }
            dropped_close_quote = false;
            step_a.push((ch, true));
            continue;
        }
        match ch {
            '‘' => {
                single_open += 1;
                dropped_close_quote = false;
                step_a.push((ch, false));
            }
            '“' => {
                double_open += 1;
                dropped_close_quote = false;
                step_a.push((ch, false));
            }
            '’' | '\'' if is_word_internal_apostrophe(chars, i) => {
                dropped_close_quote = false;
                step_a.push((ch, false));
            }
            '’' => {
                if single_open > 0 {
                    single_open -= 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else {
                    dropped_close_quote = true;
                }
            }
            '”' => {
                if double_open > 0 {
                    double_open -= 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else {
                    dropped_close_quote = true;
                }
            }
            '\'' => {
                if is_opening_straight_quote(chars, i) {
                    ascii_sq_open += 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else if ascii_sq_open > 0 {
                    ascii_sq_open -= 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else {
                    dropped_close_quote = true;
                }
            }
            '"' => {
                if is_opening_straight_quote(chars, i) {
                    ascii_dq_open += 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else if ascii_dq_open > 0 {
                    ascii_dq_open -= 1;
                    dropped_close_quote = false;
                    step_a.push((ch, false));
                } else {
                    dropped_close_quote = true;
                }
            }
            '.' if dropped_close_quote
                && step_a
                    .last()
                    .is_some_and(|&(prev, _)| is_sentence_end_mark(prev)) =>
            {
                dropped_close_quote = false;
            }
            '.' if matches!(step_a.last(), Some(&('’' | '”' | '\'' | '"', _)))
                && step_a.len() >= 2
                && is_sentence_end_mark(step_a[step_a.len() - 2].0) =>
            {
                dropped_close_quote = false;
            }
            _ => {
                dropped_close_quote = false;
                step_a.push((ch, false));
            }
        }
    }

    if !strip_punct {
        return step_a.into_iter().map(|(c, _)| c).collect();
    }

    let mut out = String::with_capacity(step_a.len());
    for (i, &(ch, _)) in step_a.iter().enumerate() {
        if matches!(ch, ',' | '.') && !should_keep_auto_punct(&step_a, i) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Strip a single trailing `.` on single-sentence dictations (leaving `...`, `!`, `?`, and multi-sentence text intact).
pub fn strip_single_sentence_period(text: &str) -> String {
    let trimmed = text.trim_end();
    let Some(body) = trimmed.strip_suffix('.') else {
        return text.to_string();
    };
    if body.is_empty() || body.ends_with('.') {
        return text.to_string();
    }
    let has_prior_sentence = body.contains(". ") || body.contains("! ") || body.contains("? ");
    if has_prior_sentence {
        text.to_string()
    } else {
        body.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filler_and_stutter_removal_collapses_spaces_and_preserves_substrings() {
        let mut proc = PostProcessor::default();
        let opts = PostProcessOptions {
            remove_fillers: true,
            language_code: Some("en".into()),
            ..Default::default()
        };

        assert_eq!(
            proc.process("So um I think uh   the the answer is hmm yes.", &opts),
            "So I think the answer is yes."
        );
        assert_eq!(proc.process("Um, hello world.", &opts), "Hello world.");
        assert_eq!(proc.process("I I I went home.", &opts), "I went home.");
        assert_eq!(proc.process("Wait, erm.", &opts), "Wait.");
        assert_eq!(proc.process("Wait, um, world.", &opts), "Wait, world.");
        assert_eq!(
            proc.process("umbrella humming uh-oh datum", &opts),
            "umbrella humming uh-oh datum"
        );
        assert_eq!(proc.process("um", &opts), "");
    }

    #[test]
    fn stutter_removal_preserves_valid_english_repeats_and_boundaries() {
        let mut proc = PostProcessor::default();
        for lang in ["en", "en-US", "EN-gb"] {
            let en = PostProcessOptions {
                remove_fillers: true,
                language_code: Some(lang.into()),
                ..Default::default()
            };
            // True stutters still collapse.
            assert_eq!(proc.process("the the answer", &en), "the answer");
            assert_eq!(proc.process("I I I went home.", &en), "I went home.");

            // Exact allowlist: had, that, very, no, really, so, bye.
            assert_eq!(
                proc.process("She had had enough.", &en),
                "She had had enough."
            );
            assert_eq!(proc.process("Had had enough.", &en), "Had had enough.");
            assert_eq!(
                proc.process("I know that that works.", &en),
                "I know that that works."
            );
            assert_eq!(
                proc.process("It is very very good.", &en),
                "It is very very good."
            );
            assert_eq!(proc.process("No no, wait.", &en), "No no, wait.");
            assert_eq!(
                proc.process("It is really really fast.", &en),
                "It is really really fast."
            );
            assert_eq!(
                proc.process("It was so so good.", &en),
                "It was so so good."
            );
            assert_eq!(proc.process("Bye bye.", &en), "Bye bye.");

            // Words outside the allowlist still collapse in English.
            assert_eq!(proc.process("is is", &en), "is");
            assert_eq!(proc.process("was was", &en), "was");
            assert_eq!(proc.process("can can", &en), "can");
            assert_eq!(proc.process("do do", &en), "do");
            assert_eq!(proc.process("did did", &en), "did");
            assert_eq!(proc.process("will will", &en), "will");
            assert_eq!(proc.process("yes yes", &en), "yes");
            assert_eq!(proc.process("far far", &en), "far");

            // Punctuation, dashes, and removed fillers break stutter runs.
            assert_eq!(proc.process("wait, wait", &en), "wait, wait");
            assert_eq!(proc.process("note; note", &en), "note; note");
            assert_eq!(proc.process("key: key", &en), "key: key");
            assert_eq!(proc.process("wait — wait", &en), "wait — wait");
            assert_eq!(proc.process("I, uh, I think", &en), "I, I think");
            assert_eq!(proc.process("the uh the answer", &en), "the the answer");
        }

        // Disabled when language_code is None.
        let none_lang = PostProcessOptions {
            remove_fillers: true,
            language_code: None,
            ..Default::default()
        };
        assert_eq!(proc.process("the the answer", &none_lang), "the the answer");
        assert_eq!(
            proc.process("I I I went home.", &none_lang),
            "I I I went home."
        );
        // Fillers still strip when language_code is None.
        assert_eq!(proc.process("Um, the the.", &none_lang), "The the.");
    }

    #[test]
    fn stutter_removal_preserves_non_english_reduplication() {
        let mut proc = PostProcessor::default();

        // Hindi reduplication (native script and romanized).
        for lang in ["hi", "hi-Deva"] {
            let native = PostProcessOptions {
                remove_fillers: true,
                romanize_output: false,
                language_code: Some(lang.into()),
                ..Default::default()
            };
            assert_eq!(proc.process("धीरे धीरे चल", &native), "धीरे धीरे चल");
            assert_eq!(proc.process("बार बार", &native), "बार बार");
            assert_eq!(proc.process("छोटे छोटे", &native), "छोटे छोटे");

            let rom = PostProcessOptions {
                romanize_output: true,
                ..native
            };
            for phrase in ["धीरे धीरे चल", "बार बार", "छोटे छोटे"]
            {
                let out = proc.process(phrase, &rom);
                let words: Vec<&str> = out.split_whitespace().collect();
                assert_eq!(
                    words[0], words[1],
                    "expected reduplication preserved in {out}"
                );
            }
        }

        // Telugu reduplication (native script and romanized).
        let te_native = PostProcessOptions {
            remove_fillers: true,
            romanize_output: false,
            language_code: Some("te".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("చిన్న చిన్న", &te_native), "చిన్న చిన్న");
        assert_eq!(proc.process("మెల్ల మెల్ల", &te_native), "మెల్ల మెల్ల");
        assert_eq!(proc.process("కొత్త కొత్త", &te_native), "కొత్త కొత్త");

        let te_rom = PostProcessOptions {
            romanize_output: true,
            ..te_native
        };
        for phrase in ["చిన్న చిన్న", "మెల్ల మెల్ల", "కొత్త కొత్త"]
        {
            let out = proc.process(phrase, &te_rom);
            let words: Vec<&str> = out.split_whitespace().collect();
            assert_eq!(
                words[0], words[1],
                "expected reduplication preserved in {out}"
            );
        }

        // German and French valid repeats.
        let de = PostProcessOptions {
            remove_fillers: true,
            language_code: Some("de".into()),
            ..Default::default()
        };
        assert_eq!(
            proc.process("die Frau, die die Tür öffnet", &de),
            "die Frau, die die Tür öffnet"
        );
        let fr = PostProcessOptions {
            remove_fillers: true,
            language_code: Some("fr".into()),
            ..Default::default()
        };
        assert_eq!(
            proc.process("nous nous sommes vus", &fr),
            "nous nous sommes vus"
        );
    }

    #[test]
    fn um_is_preserved_for_german_and_portuguese() {
        let mut proc = PostProcessor::default();
        for lang in ["de", "pt", "de-AT", "pt-BR", "DE"] {
            let opts = PostProcessOptions {
                remove_fillers: true,
                language_code: Some(lang.into()),
                ..Default::default()
            };
            assert_eq!(proc.process("Um, uh, erm, hmm.", &opts), "Um.");
            assert_eq!(
                proc.process("Ich bitte um uh Hilfe.", &opts),
                "Ich bitte um Hilfe."
            );
            assert_eq!(proc.process("um um", &opts), "um um");
        }

        let en = PostProcessOptions {
            remove_fillers: true,
            language_code: Some("en".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("Um, hello.", &en), "Hello.");
    }

    #[test]
    fn punctuation_spacing_cleanup_runs_inline() {
        let mut proc = PostProcessor::default();
        let opts = PostProcessOptions {
            remove_fillers: true,
            ..Default::default()
        };

        assert_eq!(
            proc.process("hello ,  world   ; test :  ok ?  yes !  done .", &opts),
            "hello, world; test: ok? yes! done."
        );
        assert_eq!(proc.process("a   um   ,   b  .", &opts), "a, b.");
    }

    #[test]
    fn dictionary_case_insensitive_and_leftmost_longest_and_ide_casing() {
        let mut proc = PostProcessor::from_toml(
            r#"
            fillers = ["um", "uh", "er", "ah"]

            [replacements]
            "typewarker" = "TypeWorker"
            "TNSRSR" = "tinyasr"
            "makeois" = "macOS"
            "get up" = "GitHub"
            "get up actions" = "GitHub Actions"
            "sha" = "SHA-256"
            "my email" = "alex@example.com"
            "my work email" = "alex@company.com"
            "email" = "my email"
            "git" = "git"
            "bar" = "qux"
            "foo bar" = "baz"
            "#,
        )
        .unwrap();

        let notes = PostProcessOptions {
            remove_fillers: true,
            bundle_id: Some("com.apple.Notes".into()),
            ..Default::default()
        };
        assert_eq!(
            proc.process(
                "ah typewarker uses tnsrsr on makeois with get up and get up actions and sha.",
                &notes
            ),
            "TypeWorker uses tinyasr on macOS with GitHub and GitHub Actions and SHA-256."
        );
        // Leftmost-longest prefers "my work email" over "my email" / "email", and single-pass prevents recursion.
        assert_eq!(
            proc.process("Send to my work email, my email, and email.", &notes),
            "Send to alex@company.com, alex@example.com, and my email."
        );
        // Rejected partial-word match ("afoo bar") must not mask inner valid word ("bar").
        assert_eq!(proc.process("afoo bar", &notes), "afoo qux");
        // Plain lowercase replacement capitalizes at sentence start in non-IDE apps.
        assert_eq!(proc.process("Git status", &notes), "Git status");

        // Terminals/IDEs preserve exact dictionary casing even after a stripped leading filler.
        let vscode = PostProcessOptions {
            remove_fillers: true,
            bundle_id: Some("com.microsoft.VSCode".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("Um, git status", &vscode), "git status");
    }

    #[test]
    fn regex_set_applies_version_and_time_rules_only_when_matched() {
        let mut proc = PostProcessor::from_toml(
            r#"
            fillers = ["um", "uh", "er", "ah"]

            [replacements]
            "get up" = "GitHub"

            [[regex]]
            pattern = '\b(\d+)\.O\.O\b'
            replace = "$1.0.0"

            [[regex]]
            pattern = '\b([1-9]|1[0-2])([0-5]\d)\s*(AM|PM|am|pm)\b'
            replace = "$1:$2 $3"
            "#,
        )
        .unwrap();
        let opts = PostProcessOptions {
            remove_fillers: true,
            ..Default::default()
        };

        // Version and time rules fire when RegexSet matches.
        assert_eq!(
            proc.process("Released uh 2.O.O on get up at 930 AM.", &opts),
            "Released 2.0.0 on GitHub at 9:30 AM."
        );
        assert_eq!(
            proc.process("Standup at 1245pm.", &opts),
            "Standup at 12:45 pm."
        );
        // Unmatched text bypasses all regex replacements cleanly.
        assert_eq!(
            proc.process("Plain sentence with no version or time.", &opts),
            "Plain sentence with no version or time."
        );
    }

    #[test]
    fn chat_apps_strip_only_single_sentence_trailing_period() {
        let slack = PostProcessOptions {
            remove_fillers: true,
            bundle_id: Some("com.tinyspeck.slackmacgap".into()),
            ..Default::default()
        };
        let messages = PostProcessOptions {
            remove_fillers: true,
            bundle_id: Some("com.apple.MobileSMS".into()),
            ..Default::default()
        };
        let mail = PostProcessOptions {
            remove_fillers: true,
            bundle_id: Some("com.apple.mail".into()),
            ..Default::default()
        };

        assert_eq!(finalize_transcript("Sounds good.", &slack), "Sounds good");
        assert_eq!(
            finalize_transcript("See example.com.", &messages),
            "See example.com"
        );
        assert_eq!(
            finalize_transcript("First sentence. Second sentence.", &slack),
            "First sentence. Second sentence."
        );
        assert_eq!(finalize_transcript("Wait...", &slack), "Wait...");
        assert_eq!(finalize_transcript("Ready?", &slack), "Ready?");
        assert_eq!(finalize_transcript("Sounds good.", &mail), "Sounds good.");
    }

    #[test]
    fn spoken_newline_commands_replace_after_fillers_and_strip_adjacent_punct() {
        let mut proc = PostProcessor::default();
        let opts = PostProcessOptions {
            remove_fillers: true,
            ..Default::default()
        };

        assert_eq!(
            proc.process("hello. new line world", &opts),
            "hello.\nworld"
        );
        assert_eq!(
            proc.process("hello, new line, world", &opts),
            "hello\nworld"
        );
        assert_eq!(
            proc.process("hello. New line. World", &opts),
            "hello.\nWorld"
        );
        assert_eq!(
            proc.process("hello. New paragraph. World", &opts),
            "hello.\n\nWorld"
        );
        assert_eq!(
            proc.process("first para new paragraph second para", &opts),
            "first para\n\nsecond para"
        );
        assert_eq!(
            proc.process("hello! new line world", &opts),
            "hello!\nworld"
        );
        assert_eq!(proc.process("Um, new line world", &opts), "\nworld");
        assert_eq!(
            proc.process("hello, um new line world", &opts),
            "hello\nworld"
        );
        assert_eq!(proc.process("new line", &opts), "\n");
        assert_eq!(proc.process("new paragraph.", &opts), "\n\n");
        assert_eq!(
            proc.process("renew line new lines new paragraphs", &opts),
            "renew line new lines new paragraphs"
        );
        assert_eq!(
            proc.process("hello new line new line world", &opts),
            "hello\n\nworld"
        );

        let no_fillers = PostProcessOptions {
            remove_fillers: false,
            ..Default::default()
        };
        assert_eq!(
            proc.process("hello. new line world", &no_fillers),
            "hello.\nworld"
        );
    }

    #[test]
    fn newline_policy_covers_terminals_ides_native_editors_and_defaults_to_shift_return() {
        for bundle in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "dev.warp.Warp-Stable",
            "com.mitchellh.ghostty",
            "com.github.wez.wezterm",
            "net.kovidgoyal.kitty",
            "org.alacritty",
            "io.alacritty",
            "co.zeit.hyper",
            "org.tabby",
            "dev.tabby",
            "com.microsoft.VSCode",
            "com.jetbrains.intellij",
            "com.jetbrains.pycharm",
            "dev.zed.Zed",
            "com.apple.dt.Xcode",
        ] {
            assert_eq!(
                newline_policy(Some(bundle)),
                NewlinePolicy::ReplaceWithSpace,
                "expected ReplaceWithSpace for {bundle}"
            );
        }

        for bundle in [
            "com.apple.TextEdit",
            "com.apple.Notes",
            "com.apple.mail",
            "com.apple.iWork.Pages",
        ] {
            assert_eq!(
                newline_policy(Some(bundle)),
                NewlinePolicy::PlainReturn,
                "expected PlainReturn for {bundle}"
            );
        }

        for bundle in [
            Some("com.tinyspeck.slackmacgap"),
            Some("com.google.Chrome"),
            Some("com.apple.Safari"),
            Some("company.thebrowser.Browser"),
            Some("org.mozilla.firefox"),
            Some("md.obsidian"),
            Some("notion.id"),
            Some("com.example.unknown"),
            None,
        ] {
            assert_eq!(
                newline_policy(bundle),
                NewlinePolicy::ShiftReturn,
                "expected ShiftReturn for {bundle:?}"
            );
        }
    }

    #[test]
    fn apply_newline_policy_collapses_newlines_only_for_replace_with_space() {
        let p = NewlinePolicy::ReplaceWithSpace;
        assert_eq!(apply_newline_policy("hello\nworld", p), "hello world");
        assert_eq!(apply_newline_policy("hello\n\nworld", p), "hello world");
        assert_eq!(apply_newline_policy("hello \n\n world", p), "hello world");
        assert_eq!(apply_newline_policy("hello\n\n world", p), "hello world");
        assert_eq!(apply_newline_policy("hello \n\nworld", p), "hello world");
        assert_eq!(apply_newline_policy("\n\nhello\n\n", p), "hello");
        assert_eq!(apply_newline_policy("a\r\nb", p), "a b");
        assert_eq!(apply_newline_policy("plain text", p), "plain text");
        assert_eq!(apply_newline_policy("\n\n", p), "");

        assert_eq!(
            apply_newline_policy("a\n\nb", NewlinePolicy::ShiftReturn),
            "a\n\nb"
        );
        assert_eq!(
            apply_newline_policy("a\n\nb", NewlinePolicy::PlainReturn),
            "a\n\nb"
        );

        let term = PostProcessOptions {
            bundle_id: Some("com.apple.Terminal".into()),
            ..Default::default()
        };
        let notes = PostProcessOptions {
            bundle_id: Some("com.apple.Notes".into()),
            ..Default::default()
        };
        assert_eq!(finalize_transcript("ls\n\npwd", &term), "ls pwd");
        assert_eq!(finalize_transcript("ls\n\npwd", &notes), "ls\n\npwd");
    }

    #[test]
    fn raw_ended_sentence_checks_ellipsis_first_then_single_terminators() {
        assert!(!raw_ended_sentence("Wait..."));
        assert!(!raw_ended_sentence("Wait... "));
        assert!(!raw_ended_sentence("Wait…"));
        assert!(!raw_ended_sentence("hello world"));
        assert!(!raw_ended_sentence(""));
        assert!(raw_ended_sentence("Done."));
        assert!(raw_ended_sentence("Done.  "));
        assert!(raw_ended_sentence("Ready?"));
        assert!(raw_ended_sentence("Great!"));
        assert!(raw_ended_sentence("hello\n"));
        // Spoken terminators and newline commands must not be treated as mid-sentence.
        assert!(raw_ended_sentence("Ready question mark"));
        assert!(raw_ended_sentence("Done period"));
        assert!(raw_ended_sentence("hello new line"));
        assert!(raw_ended_sentence("hello new paragraph"));
        assert!(raw_ended_sentence("Great exclamation mark"));
        assert!(raw_ended_sentence("Done, period,"));
        // Word-boundary check: must not trigger on a word merely ending in "period".
        assert!(!raw_ended_sentence("superperiod"));
    }

    #[test]
    fn vocab_exact_normalized_matching_handles_split_words_and_zero_edit_distance() {
        let toml = r#"
vocab = ["TinyDictate", "OpenAI", "Kubernetes", "Open Source", "FooBar", "foobar", "కళ"]

[replacements]
"open ai" = "OpenAI Custom"

[lang.en.replacements]
"kubernetes" = "k8s"
"#;
        let mut proc = PostProcessor::from_toml(toml).unwrap();
        let opts = PostProcessOptions {
            language_code: Some("en".into()),
            ..Default::default()
        };

        assert_eq!(
            proc.process("I tried tiny dictate and TINY   DICTATE today.", &opts),
            "I tried TinyDictate and TinyDictate today."
        );
        // Joined form and multi-word canonical form match exactly.
        assert_eq!(
            proc.process("tinydictate loves opensource and open source.", &opts),
            "TinyDictate loves Open Source and Open Source."
        );
        // Punctuation adjacent to matched phrase is preserved; internal punctuation stops joining.
        assert_eq!(
            proc.process("Use (tiny dictate), please.", &opts),
            "Use (TinyDictate), please."
        );
        assert_eq!(proc.process("tiny, dictate", &opts), "tiny, dictate");
        // Zero edit distance: near-misses must NOT match.
        assert_eq!(
            proc.process("tiny dictat kubernete", &opts),
            "tiny dictat kubernete"
        );
        // Explicit [replacements] and [lang.<code>.replacements] always win over vocab.
        assert_eq!(proc.process("open ai", &opts), "OpenAI Custom");
        assert_eq!(proc.process("kubernetes", &opts), "k8s");
        // Partial word substring boundary must NOT match.
        assert_eq!(proc.process("mytinydictate", &opts), "mytinydictate");
        // Casing preservation in Terminal/IDE keeps canonical vocab form.
        let term = PostProcessOptions {
            language_code: Some("en".into()),
            bundle_id: Some("com.apple.Terminal".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("tiny dictate", &term), "TinyDictate");
        // Case-insensitive duplicate in vocab is deterministic (last entry wins cleanly).
        assert_eq!(proc.process("FOOBAR", &opts), "foobar");
        // Indic virama / ZWJ / ZWNJ block partial-conjunct vocab matches.
        let te = PostProcessOptions {
            language_code: Some("te".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("కళ\u{0C4D}ల", &te), "కళ\u{0C4D}ల");
        assert_eq!(proc.process("కళ\u{200D}ల", &te), "కళ\u{200D}ల");
    }

    #[test]
    fn romanize_output_runs_after_pass1_and_respects_toggle() {
        let mut proc = PostProcessor::default();
        let on = PostProcessOptions {
            remove_fillers: true,
            romanize_output: true,
            auto_punctuation: true,
            builtin_loanwords: false,
            language_code: Some("te".into()),
            bundle_id: None,
        };
        assert_eq!(
            proc.process("నమస్కారం. new line ఎలా ఉన్నారు?", &on),
            "namaskaaram.\nelaa unnaaru?"
        );
        let off = PostProcessOptions {
            romanize_output: false,
            ..on
        };
        assert_eq!(proc.process("నమస్కారం", &off), "నమస్కారం");
    }

    #[test]
    fn stray_quotes_and_double_stops_are_cleaned_preserving_matched_quotes_and_apostrophes() {
        let mut proc = PostProcessor::default();
        let on = PostProcessOptions {
            remove_fillers: true,
            romanize_output: true,
            auto_punctuation: true,
            builtin_loanwords: false,
            language_code: Some("te".into()),
            bundle_id: None,
        };

        // Exact user example (native Telugu and already-romanized).
        assert_eq!(
            proc.process("రాముడంతటి గొప్పవాడు ఈ ప్రపంచంలో లేనే లేడు.’.", &on),
            "raamudantati goppavaadu ee prapanchamlo lene ledu."
        );
        assert_eq!(
            proc.process("Raamudantati goppavaadu ee prapanchanlo lene ledu.’.", &on),
            "Raamudantati goppavaadu ee prapanchanlo lene ledu."
        );
        // Literal double-stop patterns with curly and straight ASCII closing quotes.
        assert_eq!(proc.process("Hello.’.", &on), "Hello.");
        assert_eq!(proc.process("Hello.”.", &on), "Hello.");
        assert_eq!(proc.process("Hello.'.", &on), "Hello.");
        assert_eq!(proc.process("Hello.\".", &on), "Hello.");
        assert_eq!(
            proc.process("Raamalakshmana ante annadammulu ee lokamlone ler.'.", &on),
            "Raamalakshmana ante annadammulu ee lokamlone ler."
        );
        assert_eq!(
            proc.process(
                "raamudu seeta ante aadarsha dampatulu illu kondalu lene leru.'.",
                &on
            ),
            "raamudu seeta ante aadarsha dampatulu illu kondalu lene leru."
        );
        assert_eq!(proc.process("Hello.’", &on), "Hello.");
        assert_eq!(proc.process("Hello.'", &on), "Hello.");
        assert_eq!(proc.process("Hello?”", &on), "Hello?");
        assert_eq!(proc.process("Hello?’.", &on), "Hello?");
        assert_eq!(proc.process("Wait...’.", &on), "Wait...");
        assert_eq!(proc.process("Wait...'.", &on), "Wait...");

        // Matched opening/closing quotes (curly and straight) stay intact; redundant trailing '.' collapses.
        assert_eq!(proc.process("She said “hello.”", &on), "She said “hello.”");
        assert_eq!(proc.process("She said “hello”.", &on), "She said “hello”.");
        assert_eq!(proc.process("She said “hello.”.", &on), "She said “hello.”");
        assert_eq!(
            proc.process("She said \"hello.\".", &on),
            "She said \"hello.\""
        );
        assert_eq!(
            proc.process("He said 'don't go'.", &on),
            "He said 'don't go'."
        );
        assert_eq!(
            proc.process("He said ‘don’t go’.", &on),
            "He said ‘don’t go’."
        );

        // Word-internal apostrophes (curly and straight) are never removed.
        assert_eq!(
            proc.process("Don’t worry, it’s fine.", &on),
            "Don’t worry, it’s fine."
        );
        assert_eq!(
            proc.process("Don't worry, it’s o’clock.’", &on),
            "Don't worry, it’s o’clock."
        );
    }

    #[test]
    fn auto_punctuation_off_strips_word_and_sentence_commas_and_periods_safely() {
        let mut proc = PostProcessor::from_toml(
            r#"
            [replacements]
            "dr smith" = "Dr. Smith"
            "corp" = "Acme, Inc."
            "#,
        )
        .unwrap();
        let off = PostProcessOptions {
            remove_fillers: true,
            romanize_output: true,
            auto_punctuation: false,
            builtin_loanwords: false,
            language_code: Some("te".into()),
            bundle_id: Some("com.apple.mail".into()),
        };

        // User example with Auto Punctuation off (in non-chat app too).
        assert_eq!(
            proc.process("రాముడంతటి గొప్పవాడు ఈ ప్రపంచంలో లేనే లేడు.’.", &off),
            "raamudantati goppavaadu ee prapanchamlo lene ledu"
        );
        // Word/sentence commas and periods stripped; ? and ! kept.
        assert_eq!(
            proc.process("Hello, world. Are you sure? Yes, really!", &off),
            "Hello world Are you sure? Yes really!"
        );
        assert_eq!(proc.process("She said “hello.”.", &off), "She said “hello”");
        // Decimals, thousands separators, filenames, URLs, and ellipses preserved.
        assert_eq!(
            proc.process(
                "Cost is 1,000.50, or .5, see src/hud.rs, .env, and https://example.com/a.b?x=1.2.",
                &off
            ),
            "Cost is 1,000.50 or .5 see src/hud.rs .env and https://example.com/a.b?x=1.2"
        );
        assert_eq!(proc.process("Wait... really.", &off), "Wait... really");
        assert_eq!(proc.process("Wait...’.", &off), "Wait...");
        assert_eq!(proc.process("Edit README.md.", &off), "Edit README.md");
        assert_eq!(proc.process("1,000, done.", &off), "1,000 done");
        // Punctuation from dictionary.toml replacements preserved; adjacent unprotected '.' removed.
        assert_eq!(
            proc.process("Ask dr smith, at corp.", &off),
            "Ask Dr. Smith at Acme, Inc."
        );
        // Spoken newline strips preceding '.' cleanly when Auto Punctuation is off.
        assert_eq!(proc.process("hello. new line world.", &off), "hello\nworld");
        // Word-internal apostrophes still kept.
        assert_eq!(proc.process("Don’t stop, wait.", &off), "Don’t stop wait");
    }

    #[test]
    fn starter_dictionary_is_valid_toml_and_created_once() {
        let tmp = std::env::temp_dir().join(format!("hush-dict-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let path = tmp.join("dictionary.toml");
        ensure_dictionary_file_at(&path);
        let starter = fs::read_to_string(&path).unwrap();
        assert!(
            !PostProcessor::from_toml(&starter)
                .unwrap()
                .has_custom_rules()
        );

        fs::write(&path, "[replacements]\n\"foo\" = \"bar\"\n").unwrap();
        ensure_dictionary_file_at(&path);
        assert!(fs::read_to_string(&path).unwrap().contains("foo"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builtin_telugu_loanwords_handle_modes_suffixes_and_native_words() {
        let mut proc = PostProcessor::default();
        let native_on = PostProcessOptions {
            romanize_output: false,
            builtin_loanwords: true,
            language_code: Some("te".into()),
            ..Default::default()
        };
        let rom_on = PostProcessOptions {
            romanize_output: true,
            ..native_on.clone()
        };
        let native_off = PostProcessOptions {
            builtin_loanwords: false,
            ..native_on.clone()
        };
        let rom_off = PostProcessOptions {
            builtin_loanwords: false,
            ..rom_on.clone()
        };

        // Bare and suffixed (with and without ZWNJ) in both romanization modes.
        assert_eq!(proc.process("డిస్కషన్", &native_on), "discussion");
        assert_eq!(proc.process("డిస్కషన్", &rom_on), "discussion");
        assert_eq!(proc.process("డిస్కషన్లో", &native_on), "discussionలో");
        assert_eq!(proc.process("డిస్కషన్లో", &rom_on), "discussionlo");
        assert_eq!(proc.process("డిస్కషన్\u{200C}లో", &native_on), "discussionలో");
        assert_eq!(proc.process("డిస్కషన్\u{200C}లో", &rom_on), "discussionlo");
        assert_eq!(proc.process("డిస్కషన్\u{200C}కి", &rom_on), "discussionki");
        assert_eq!(proc.process("డిస్కషన్\u{200C}గా", &rom_on), "discussiongaa");
        assert_eq!(proc.process("డిస్కషన్లు", &rom_on), "discussionlu");
        assert_eq!(proc.process("డిస్కషన్లోనే", &rom_on), "discussionlone");

        // Unlisted stacked suffix is not falsely split (beta limit).
        assert_eq!(proc.process("డిస్కషన్లలో", &native_on), "డిస్కషన్లలో");

        // Default off leaves words untouched.
        assert_eq!(proc.process("డిస్కషన్", &native_off), "డిస్కషన్");
        assert_eq!(proc.process("డిస్కషన్", &rom_off), "diskashan");

        // Native Telugu words are never rewritten.
        for word in ["బాంబులకి", "కత్తులకి", "మంచిగా", "చేసుకోవచ్చు", "అందుకే", "రాముడు"]
        {
            assert_eq!(proc.process(word, &native_on), word);
        }
    }

    #[test]
    fn user_overrides_disable_and_case_only_rules_behave_accurately() {
        // Disabling a built-in stem with exact equality must match builtin_loanwords=false
        // identically in both romanization modes (never leaving a half-romanized stem).
        let mut disabled = PostProcessor::from_toml(
            r#"
            [lang.te.replacements]
            "డిస్కషన్" = "డిస్కషన్"
            "#,
        )
        .unwrap();
        let mut base = PostProcessor::default();
        for romanize in [false, true] {
            let with_override = PostProcessOptions {
                romanize_output: romanize,
                builtin_loanwords: true,
                language_code: Some("te".into()),
                ..Default::default()
            };
            let with_off = PostProcessOptions {
                builtin_loanwords: false,
                ..with_override.clone()
            };
            for input in ["డిస్కషన్", "డిస్కషన్లో", "డిస్కషన్\u{200C}లో"]
            {
                assert_eq!(
                    disabled.process(input, &with_override),
                    base.process(input, &with_off),
                    "romanize={romanize} input={input:?}"
                );
            }
        }

        // Custom override inherits built-in suffix matching.
        let mut custom = PostProcessor::from_toml(
            r#"
            [lang.te.replacements]
            "డిస్కషన్" = "chat"
            "#,
        )
        .unwrap();
        let te_native = PostProcessOptions {
            romanize_output: false,
            builtin_loanwords: true,
            language_code: Some("te".into()),
            ..Default::default()
        };
        let te_rom = PostProcessOptions {
            romanize_output: true,
            ..te_native.clone()
        };
        assert_eq!(custom.process("డిస్కషన్లో", &te_native), "chatలో");
        assert_eq!(custom.process("డిస్కషన్\u{200C}లో", &te_rom), "chatlo");

        // Case-only rule ("github" = "GitHub") must still rewrite.
        let mut casing = PostProcessor::from_toml(
            r#"
            [replacements]
            "github" = "GitHub"
            "#,
        )
        .unwrap();
        let en = PostProcessOptions {
            language_code: Some("en".into()),
            ..Default::default()
        };
        assert_eq!(casing.process("push to github", &en), "push to GitHub");
    }

    #[test]
    fn post_romanization_rules_lang_scoping_and_no_chaining() {
        let mut proc = PostProcessor::from_toml(
            r#"
            [replacements]
            "diskashan" = "discussion"
            "foo" = "foo bar"

            [lang.te.replacements]
            "teonly" = "TeluguOnly"
            "#,
        )
        .unwrap();
        let te = PostProcessOptions {
            romanize_output: true,
            builtin_loanwords: false,
            language_code: Some("te".into()),
            ..Default::default()
        };
        let te_in = PostProcessOptions {
            language_code: Some("te-IN".into()),
            ..te.clone()
        };
        let en = PostProcessOptions {
            language_code: Some("en".into()),
            ..te.clone()
        };

        // Global replacement matches romanized Telugu without [[regex]].
        assert_eq!(proc.process("డిస్కషన్", &te), "discussion");
        // No chaining / double-replacement across Pass 1 and Pass 2.
        assert_eq!(proc.process("foo", &en), "foo bar");
        // Language-scoped rule fires only for matching language / primary subtag.
        assert_eq!(proc.process("teonly", &te), "TeluguOnly");
        assert_eq!(proc.process("teonly", &te_in), "TeluguOnly");
        assert_eq!(proc.process("teonly", &en), "teonly");
    }

    #[test]
    fn indic_word_marks_prevent_splitting_conjuncts_nukta_and_joiners() {
        let mut proc = PostProcessor::from_toml(
            r#"
            [replacements]
            "రామ" = "RAMA"
            "क" = "K"
            "#,
        )
        .unwrap();
        let opts = PostProcessOptions {
            language_code: Some("te".into()),
            ..Default::default()
        };

        // Virama, ZWNJ, and ZWJ continue the word and block partial-stem matches.
        assert_eq!(proc.process("రామ\u{0C4D}", &opts), "రామ\u{0C4D}");
        assert_eq!(proc.process("రామ\u{200C}x", &opts), "రామ\u{200C}x");
        assert_eq!(proc.process("రామ\u{200D}x", &opts), "రామ\u{200D}x");
        // Nukta continues the word in Devanagari.
        assert_eq!(proc.process("क\u{093C}", &opts), "क\u{093C}");
        // Indic punctuation (danda) remains a word boundary.
        assert_eq!(proc.process("రామ।", &opts), "RAMA।");
        assert_eq!(proc.process("రామ॥", &opts), "RAMA॥");
    }

    #[test]
    fn load_with_status_and_reload_if_changed_handle_errors_safely() {
        let tmp = std::env::temp_dir().join(format!("hush-reload-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("dictionary.toml");
        let base_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let write_with_time = |content: &str, secs: u64| {
            fs::write(&path, content).unwrap();
            let f = fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(base_time + std::time::Duration::from_secs(secs))
                .unwrap();
        };

        // Broken file at launch surfaces an error and records mtime (no repeated error spam).
        write_with_time("[replacements\nbroken", 1);
        let (mut proc, init_err) = PostProcessor::load_with_status(&path);
        assert!(init_err.is_some());
        assert_eq!(proc.reload_if_changed(), Ok(false));

        // Fixing the file reloads cleanly.
        write_with_time("[replacements]\n\"abc\" = \"XYZ\"\n", 2);
        assert_eq!(proc.reload_if_changed(), Ok(true));
        let en = PostProcessOptions {
            language_code: Some("en".into()),
            ..Default::default()
        };
        assert_eq!(proc.process("abc", &en), "XYZ");

        // Subsequent invalid edit returns Err while keeping previous valid rules active.
        write_with_time("[replacements\nstill broken", 3);
        assert!(proc.reload_if_changed().is_err());
        assert_eq!(proc.process("abc", &en), "XYZ");
        assert_eq!(proc.reload_if_changed(), Ok(false));

        // Fixing again clears and reloads new rules.
        write_with_time("[replacements]\n\"abc\" = \"DONE\"\n", 4);
        assert_eq!(proc.reload_if_changed(), Ok(true));
        assert_eq!(proc.process("abc", &en), "DONE");

        let _ = fs::remove_dir_all(&tmp);
    }
}

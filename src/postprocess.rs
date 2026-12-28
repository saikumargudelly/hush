use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use aho_corasick::{AhoCorasick, Input, MatchKind};
use regex::{Regex, RegexSet};
use serde::Deserialize;

use crate::models_manifest::app_support_dir;
use crate::romanize::{has_romanizable_chars, romanize_text};

const STARTER_DICTIONARY: &str = r#"# Hush Personal Dictionary, Fillers & Regex Rules
# Compiled once at startup. Restart Hush after saving edits.
#
# fillers = ["um", "uh", "erm", "hmm"]
#
# [replacements]
# "typewarker" = "TypeWorker"
# "TNSRSR" = "tinyasr"
# "makeois" = "macOS"
# "get up" = "GitHub"
# "sha" = "SHA-256"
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

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default = "default_fillers")]
    fillers: Vec<String>,
    #[serde(default)]
    replacements: BTreeMap<String, String>,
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
    Replacement(String),
    Filler,
    Command(&'static str),
}

struct RegexRule {
    regex: Regex,
    replace: String,
}

/// Precompiled single-pass text post-processor:
/// - Pass 1: one `AhoCorasick` (`ascii_case_insensitive`, `LeftmostLongest`) scan handling
///   `[replacements]`, `fillers`, and spoken commands while collapsing spaces and fixing
///   punctuation spacing inline inside a reusable `scratch` buffer.
/// - Pass 2: `RegexSet` fast gate running only matching `[[regex]]` rules.
pub struct PostProcessor {
    matcher: Option<AhoCorasick>,
    actions: Vec<RuleAction>,
    regex_set: RegexSet,
    regex_rules: Vec<RegexRule>,
    replacement_count: usize,
    scratch: String,
    romanize_scratch: String,
}

impl Default for PostProcessor {
    fn default() -> Self {
        Self::from_parts(&default_fillers(), BTreeMap::new(), Vec::new())
            .expect("default PostProcessor rules must compile")
    }
}

impl PostProcessor {
    /// Load and compile `dictionary.toml` once at startup, falling back to defaults if missing or invalid.
    pub fn load(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        match Self::from_toml(&text) {
            Ok(proc) => proc,
            Err(err) => {
                eprintln!("[hush-postproc] failed to load {}: {err}", path.display());
                Self::default()
            }
        }
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        let raw: RawConfig =
            toml::from_str(text).map_err(|e| format!("parse dictionary.toml: {e}"))?;
        Self::from_parts(&raw.fillers, raw.replacements, raw.regex)
    }

    fn from_parts(
        fillers: &[String],
        replacements: BTreeMap<String, String>,
        regex_defs: Vec<RawRegexRule>,
    ) -> Result<Self, String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut patterns: Vec<String> = Vec::new();
        let mut actions: Vec<RuleAction> = Vec::new();
        let mut replacement_count = 0usize;

        for (raw_key, value) in replacements {
            let key = raw_key.trim();
            if key.is_empty() {
                continue;
            }
            let lower = key.to_ascii_lowercase();
            if seen.insert(lower) {
                patterns.push(key.to_string());
                actions.push(RuleAction::Replacement(value));
                replacement_count += 1;
            }
        }

        for raw_filler in fillers {
            let filler = raw_filler.trim();
            if filler.is_empty() {
                continue;
            }
            let lower = filler.to_ascii_lowercase();
            if seen.insert(lower) {
                patterns.push(filler.to_string());
                actions.push(RuleAction::Filler);
            }
        }

        for &(phrase, replacement) in SPOKEN_COMMANDS {
            if seen.insert(phrase.to_string()) {
                patterns.push(phrase.to_string());
                actions.push(RuleAction::Command(replacement));
            }
        }

        let matcher = if patterns.is_empty() {
            None
        } else {
            Some(
                AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(&patterns)
                    .map_err(|e| format!("build AhoCorasick matcher: {e}"))?,
            )
        };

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
            matcher,
            actions,
            regex_set,
            regex_rules,
            replacement_count,
            scratch: String::with_capacity(256),
            romanize_scratch: String::new(),
        })
    }

    pub fn has_custom_rules(&self) -> bool {
        self.replacement_count > 0 || !self.regex_rules.is_empty()
    }

    /// Process `text` through Pass 1 (`AhoCorasick` + inline space/punctuation cleanup),
    /// optional Tier-1 romanization, and Pass 2 (`RegexSet`-gated structural rules).
    pub fn process(&mut self, text: &str, opts: &PostProcessOptions) -> String {
        if text.is_empty() {
            return String::new();
        }
        let preserve_exact_casing = is_terminal_or_ide(opts.bundle_id.as_deref());
        let remove_stutters =
            opts.remove_fillers && is_english_language(opts.language_code.as_deref());
        self.scratch.clear();
        let mut protected_ranges: Vec<(usize, usize)> = Vec::new();
        let mut cap_next = false;
        let mut after_filler = false;
        let mut prev_word_range: Option<(usize, usize)> = None;

        if let Some(ac) = &self.matcher {
            let mut pos = 0usize;
            while pos < text.len()
                && let Some(mat) = ac.find(Input::new(text).span(pos..text.len()))
            {
                let start = mat.start();
                let end = mat.end();
                let action = &self.actions[mat.pattern().as_usize()];
                let is_filler = matches!(action, RuleAction::Filler);
                if !is_word_boundary_ok(text, start, end, is_filler) {
                    // Advance by one scalar so a rejected partial-word match never masks a valid inner one.
                    let next_pos = start + text[start..].chars().next().map_or(1, char::len_utf8);
                    push_unmatched(
                        &mut self.scratch,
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
                        &mut self.scratch,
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
                        if self.scratch.is_empty()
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
                            &mut self.scratch,
                            &text[start..end],
                            false,
                            &mut cap_next,
                            &mut after_filler,
                            &mut prev_word_range,
                        );
                    }
                    RuleAction::Command(repl) => {
                        while self.scratch.ends_with([' ', '\t', ',', ';', ':']) {
                            self.scratch.pop();
                        }
                        self.scratch.push_str(repl);
                        cap_next = false;
                        after_filler = false;
                        prev_word_range = None;
                        pos = skip_command_trailing(text, end);
                        continue;
                    }
                    RuleAction::Replacement(repl) => {
                        let source = &text[start..end];
                        let should_cap = !preserve_exact_casing
                            && ((cap_next && is_plain_lowercase(repl))
                                || should_capitalize_replacement(source, repl));
                        cap_next = false;
                        after_filler = false;
                        let repl_start = self.scratch.len();
                        if should_cap {
                            push_capitalized(&mut self.scratch, repl);
                        } else {
                            self.scratch.push_str(repl);
                        }
                        if !opts.auto_punctuation {
                            protected_ranges.push((repl_start, self.scratch.len()));
                        }
                        prev_word_range = None;
                    }
                }
                pos = end;
            }
            if pos < text.len() {
                push_unmatched(
                    &mut self.scratch,
                    &text[pos..],
                    remove_stutters,
                    &mut cap_next,
                    &mut after_filler,
                    &mut prev_word_range,
                );
            }
        } else {
            push_unmatched(
                &mut self.scratch,
                text,
                remove_stutters,
                &mut cap_next,
                &mut after_filler,
                &mut prev_word_range,
            );
        }

        while self.scratch.ends_with(' ') {
            self.scratch.pop();
        }
        if let Some((_, last_end)) = protected_ranges.last_mut() {
            *last_end = (*last_end).min(self.scratch.len());
        }

        let cleaned = if !opts.auto_punctuation && !protected_ranges.is_empty() {
            let tagged = build_tagged_chars(
                &self.scratch,
                &protected_ranges,
                opts.romanize_output,
                opts.language_code.as_deref(),
            );
            clean_quotes_and_auto_punct(&tagged, true)
        } else {
            let after_pass1 = if opts.romanize_output && has_romanizable_chars(&self.scratch) {
                self.romanize_scratch = romanize_text(&self.scratch, opts.language_code.as_deref());
                &self.romanize_scratch
            } else {
                &self.scratch
            };
            if !opts.auto_punctuation || after_pass1.contains(['’', '”', '\'', '"']) {
                let tagged: Vec<(char, bool)> = after_pass1.chars().map(|ch| (ch, false)).collect();
                clean_quotes_and_auto_punct(&tagged, !opts.auto_punctuation)
            } else {
                after_pass1.to_string()
            }
        };

        if self.regex_set.is_empty() {
            return cleaned;
        }
        let matches = self.regex_set.matches(&cleaned);
        if !matches.matched_any() {
            return cleaned;
        }
        let mut current = Cow::Owned(cleaned);
        for idx in matches.iter() {
            let rule = &self.regex_rules[idx];
            if let Cow::Owned(replaced) = rule.regex.replace_all(&current, rule.replace.as_str()) {
                current = Cow::Owned(replaced);
            }
        }
        current.into_owned()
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
    pub language_code: Option<String>,
    pub bundle_id: Option<String>,
}

impl Default for PostProcessOptions {
    fn default() -> Self {
        Self {
            remove_fillers: false,
            romanize_output: false,
            auto_punctuation: true,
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

/// Apply final whole-dictation formatting (strip trailing period on single-sentence chat messages).
pub fn finalize_transcript(full_text: &str, opts: &PostProcessOptions) -> String {
    if is_chat_app(opts.bundle_id.as_deref()) {
        strip_single_sentence_period(full_text)
    } else {
        full_text.to_string()
    }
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

fn is_adjacent_word_char(ch: char, is_filler: bool) -> bool {
    if is_filler && matches!(ch, '-' | '\'') {
        return true;
    }
    if ch.is_ascii() {
        ch.is_ascii_alphanumeric() || ch == '_'
    } else {
        ch.is_alphanumeric()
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

fn build_tagged_chars(
    text: &str,
    protected_ranges: &[(usize, usize)],
    romanize: bool,
    lang_code: Option<&str>,
) -> Vec<(char, bool)> {
    let mut out = Vec::with_capacity(text.len());
    let mut cursor = 0usize;
    let push_seg = |dst: &mut Vec<(char, bool)>, seg: &str, protected: bool| {
        if romanize && has_romanizable_chars(seg) {
            dst.extend(
                romanize_text(seg, lang_code)
                    .chars()
                    .map(|c| (c, protected)),
            );
        } else {
            dst.extend(seg.chars().map(|c| (c, protected)));
        }
    };
    for &(start, end) in protected_ranges {
        if start > cursor {
            push_seg(&mut out, &text[cursor..start], false);
        }
        if end > start {
            push_seg(&mut out, &text[start..end], true);
        }
        cursor = end.max(cursor);
    }
    if cursor < text.len() {
        push_seg(&mut out, &text[cursor..], false);
    }
    out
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
    fn romanize_output_runs_after_pass1_and_respects_toggle() {
        let mut proc = PostProcessor::default();
        let on = PostProcessOptions {
            remove_fillers: true,
            romanize_output: true,
            auto_punctuation: true,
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
}

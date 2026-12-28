/// Transliterate supported Tier-1 non-Latin scripts into readable Latin letters.
///
/// Uses `lang_code` (e.g. `"hi"`, `"uk"`, `"bg"`, `"te"`) for language-specific
/// rules such as Cyrillic `г`/`и`/`щ`/`ъ` and Devanagari schwa deletion.
/// Latin text and unsupported scripts (e.g. Arabic, Hebrew, Chinese/Kanji, Thai)
/// pass through untouched.
pub fn has_romanizable_chars(text: &str) -> bool {
    text.chars().any(is_supported_char)
}

pub fn romanize_text(text: &str, lang_code: Option<&str>) -> String {
    if !has_romanizable_chars(text) {
        return text.to_string();
    }

    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let lang = lang_code.unwrap_or("");

    while i < chars.len() {
        let ch = chars[i];
        if let Some(script) = iscii_script_of(ch) {
            i = romanize_indic_char(&chars, i, script, lang, &mut out);
        } else if ('\u{0B80}'..='\u{0BFF}').contains(&ch) {
            i = romanize_tamil_char(&chars, i, &mut out);
        } else if ('\u{0D80}'..='\u{0DFF}').contains(&ch) {
            i = romanize_sinhala_char(&chars, i, &mut out);
        } else if ('\u{0400}'..='\u{04FF}').contains(&ch) {
            i = romanize_cyrillic_char(&chars, i, lang, &mut out);
        } else if ('\u{0370}'..='\u{03FF}').contains(&ch) {
            i = romanize_greek_char(&chars, i, &mut out);
        } else if ('\u{10A0}'..='\u{10FF}').contains(&ch) {
            i = romanize_georgian_char(&chars, i, &mut out);
        } else if ('\u{0530}'..='\u{058F}').contains(&ch) {
            i = romanize_armenian_char(&chars, i, &mut out);
        } else if ('\u{AC00}'..='\u{D7AF}').contains(&ch) {
            out.push_str(&romanize_hangul(ch));
            i += 1;
        } else if ('\u{3040}'..='\u{30FF}').contains(&ch) {
            i = romanize_kana_char(&chars, i, &mut out);
        } else if ('\u{1200}'..='\u{137F}').contains(&ch) {
            romanize_ethiopic_char(ch, &mut out);
            i += 1;
        } else {
            out.push(ch);
            i += 1;
        }
    }

    out
}

fn is_supported_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0370}'..='\u{03FF}' // Greek
            | '\u{0400}'..='\u{04FF}' // Cyrillic
            | '\u{0530}'..='\u{058F}' // Armenian
            | '\u{0900}'..='\u{0DFF}' // Indic / Brahmic (10 blocks)
            | '\u{10A0}'..='\u{10FF}' // Georgian
            | '\u{1200}'..='\u{137F}' // Ethiopic
            | '\u{3040}'..='\u{30FF}' // Japanese Hiragana & Katakana
            | '\u{AC00}'..='\u{D7AF}' // Korean Hangul syllables
    )
}

// ---------- Case Helpers ----------

fn emit_cased(out: &mut String, mapped: &str, ch: char, next: Option<char>) {
    if mapped.is_empty() {
        return;
    }
    if ch.is_uppercase() {
        if next.is_some_and(char::is_uppercase) {
            for uc in mapped.chars().flat_map(char::to_uppercase) {
                out.push(uc);
            }
        } else {
            let mut chars = mapped.chars();
            if let Some(first) = chars.next() {
                for uc in first.to_uppercase() {
                    out.push(uc);
                }
                out.push_str(chars.as_str());
            }
        }
    } else {
        out.push_str(mapped);
    }
}

// ---------- Indic / Brahmic Scripts (10 blocks) ----------

#[derive(Clone, Copy, PartialEq, Eq)]
struct IsciiScript {
    base: u32,
    vocalic_r: &'static str,
    vocalic_rr: &'static str,
    drop_final_schwa: bool,
    anusvara_ng: bool,
}

fn iscii_script_of(ch: char) -> Option<IsciiScript> {
    let cp = ch as u32;
    Some(match cp {
        0x0900..=0x097F => IsciiScript {
            base: 0x0900,
            vocalic_r: "ri",
            vocalic_rr: "ree",
            drop_final_schwa: true,
            anusvara_ng: false,
        },
        0x0980..=0x09FF => IsciiScript {
            base: 0x0980,
            vocalic_r: "ri",
            vocalic_rr: "ree",
            drop_final_schwa: true,
            anusvara_ng: true,
        },
        0x0A00..=0x0A7F => IsciiScript {
            base: 0x0A00,
            vocalic_r: "ri",
            vocalic_rr: "ree",
            drop_final_schwa: true,
            anusvara_ng: false,
        },
        0x0A80..=0x0AFF => IsciiScript {
            base: 0x0A80,
            vocalic_r: "ru",
            vocalic_rr: "roo",
            drop_final_schwa: true,
            anusvara_ng: false,
        },
        0x0B00..=0x0B7F => IsciiScript {
            base: 0x0B00,
            vocalic_r: "ru",
            vocalic_rr: "roo",
            drop_final_schwa: false,
            anusvara_ng: false,
        },
        0x0C00..=0x0C7F => IsciiScript {
            base: 0x0C00,
            vocalic_r: "ru",
            vocalic_rr: "roo",
            drop_final_schwa: false,
            anusvara_ng: false,
        },
        0x0C80..=0x0CFF => IsciiScript {
            base: 0x0C80,
            vocalic_r: "ru",
            vocalic_rr: "roo",
            drop_final_schwa: false,
            anusvara_ng: false,
        },
        0x0D00..=0x0D7F => IsciiScript {
            base: 0x0D00,
            vocalic_r: "ru",
            vocalic_rr: "roo",
            drop_final_schwa: false,
            anusvara_ng: false,
        },
        _ => return None,
    })
}

fn is_in_block(ch: char, base: u32) -> bool {
    let cp = ch as u32;
    cp >= base && cp < base + 0x80
}

fn iscii_vowel(off: u32, script: IsciiScript) -> Option<&'static str> {
    Some(match off {
        0x05 => "a",
        0x06 => "aa",
        0x07 => "i",
        0x08 => "ee",
        0x09 => "u",
        0x0A => "oo",
        0x0B => script.vocalic_r,
        0x0C => "lu",
        0x0D..=0x0F => "e",
        0x10 => "ai",
        0x11..=0x13 => "o",
        0x14 => "au",
        0x60 => script.vocalic_rr,
        0x61 => "loo",
        _ => return None,
    })
}

fn iscii_consonant(off: u32) -> Option<&'static str> {
    Some(match off {
        0x15 => "k",
        0x16 => "kh",
        0x17 => "g",
        0x18 => "gh",
        0x19 => "ng",
        0x1A => "ch",
        0x1B => "chh",
        0x1C => "j",
        0x1D => "jh",
        0x1E => "ny",
        0x1F => "t",
        0x20 => "th",
        0x21 => "d",
        0x22 => "dh",
        0x23 => "n",
        0x24 => "t",
        0x25 => "th",
        0x26 => "d",
        0x27 => "dh",
        0x28 | 0x29 => "n",
        0x2A => "p",
        0x2B => "ph",
        0x2C => "b",
        0x2D => "bh",
        0x2E => "m",
        0x2F => "y",
        0x30 | 0x31 => "r",
        0x32 | 0x33 => "l",
        0x34 => "zh",
        0x35 => "v",
        0x36 | 0x37 => "sh",
        0x38 => "s",
        0x39 => "h",
        _ => return None,
    })
}

fn iscii_matra(off: u32, script: IsciiScript) -> Option<&'static str> {
    Some(match off {
        0x3E => "aa",
        0x3F => "i",
        0x40 => "ee",
        0x41 => "u",
        0x42 => "oo",
        0x43 => script.vocalic_r,
        0x44 => script.vocalic_rr,
        0x45..=0x47 => "e",
        0x48 => "ai",
        0x49..=0x4B => "o",
        0x4C => "au",
        0x62 => "lu",
        0x63 => "loo",
        _ => return None,
    })
}

fn iscii_special_consonant(ch: char) -> Option<&'static str> {
    Some(match ch {
        // Devanagari nukta consonants (precomposed)
        '\u{0958}' => "q",
        '\u{0959}' => "kh",
        '\u{095A}' => "gh",
        '\u{095B}' => "z",
        '\u{095C}' => "d",
        '\u{095D}' => "dh",
        '\u{095E}' => "f",
        '\u{095F}' => "y",
        // Bengali & Assamese
        '\u{09DC}' => "r",
        '\u{09DD}' => "rh",
        '\u{09DF}' => "y",
        '\u{09F0}' => "r",
        '\u{09F1}' => "w",
        // Gurmukhi nukta consonants (precomposed)
        '\u{0A59}' => "kh",
        '\u{0A5A}' => "gh",
        '\u{0A5B}' => "z",
        '\u{0A5C}' => "r",
        '\u{0A5E}' => "f",
        // Odia
        '\u{0B5C}' => "d",
        '\u{0B5D}' => "dh",
        '\u{0B5F}' => "y",
        '\u{0B71}' => "w",
        // Telugu historic affricates
        '\u{0C58}' => "ts",
        '\u{0C59}' => "dz",
        _ => return None,
    })
}

fn iscii_nukta_pair(base_off: u32) -> Option<&'static str> {
    Some(match base_off {
        0x15 => "q",
        0x16 => "kh",
        0x17 => "gh",
        0x1C => "z",
        0x21 => "d",
        0x22 => "dh",
        0x2B => "f",
        0x2F => "y",
        _ => return None,
    })
}

fn iscii_is_word_end(chars: &[char], next_idx: usize, base: u32) -> bool {
    let Some(&next) = chars.get(next_idx) else {
        return true;
    };
    !is_in_block(next, base) || matches!(next as u32 - base, 0x64 | 0x65)
}

fn has_prior_word_letter(chars: &[char], idx: usize, base: u32) -> bool {
    if idx == 0 {
        return false;
    }
    let prev = chars[idx - 1];
    is_in_block(prev, base) && !matches!(prev as u32 - base, 0x64 | 0x65)
}

fn prev_was_virama(chars: &[char], idx: usize, base: u32) -> bool {
    idx > 0 && is_in_block(chars[idx - 1], base) && chars[idx - 1] as u32 - base == 0x4D
}

fn romanize_indic_char(
    chars: &[char],
    i: usize,
    script: IsciiScript,
    lang: &str,
    out: &mut String,
) -> usize {
    let ch = chars[i];
    let base = script.base;
    let off = ch as u32 - base;

    // Script-specific standalone letters (no inherent 'a').
    match ch {
        '\u{09CE}' => {
            out.push('t'); // Bengali khanda ta
            return i + 1;
        }
        '\u{0950}' | '\u{0AD0}' => {
            out.push_str("om");
            return i + 1;
        }
        '\u{0964}' | '\u{0965}' => {
            out.push('.');
            return i + 1;
        }
        '\u{0D7A}' | '\u{0D7B}' => {
            out.push('n'); // Malayalam chillu n
            return i + 1;
        }
        '\u{0D7C}' => {
            out.push('r'); // Malayalam chillu r
            return i + 1;
        }
        '\u{0D7D}' | '\u{0D7E}' => {
            out.push('l'); // Malayalam chillu l
            return i + 1;
        }
        '\u{0D7F}' => {
            out.push('k'); // Malayalam chillu k
            return i + 1;
        }
        '\u{0A70}' => {
            // Gurmukhi tippi (nasal marker)
            let nasal = iscii_anusvara_char(chars, i, base, script, lang);
            out.push_str(nasal);
            return i + 1;
        }
        '\u{0A71}' => {
            // Gurmukhi addak geminates the following consonant.
            if let Some(&next) = chars.get(i + 1)
                && is_in_block(next, base)
                && let Some(cons) = iscii_consonant(next as u32 - base)
                && let Some(first) = cons.chars().next()
            {
                out.push(first);
            }
            return i + 1;
        }
        _ => {}
    }

    let cons_pair = if let Some(special) = iscii_special_consonant(ch) {
        Some((special, i + 1))
    } else if let Some(cons) = iscii_consonant(off) {
        if let Some(&nukta) = chars.get(i + 1)
            && is_in_block(nukta, base)
            && nukta as u32 - base == 0x3C
        {
            Some((iscii_nukta_pair(off).unwrap_or(cons), i + 2))
        } else {
            Some((cons, i + 1))
        }
    } else {
        None
    };

    if let Some((cons, mut next_i)) = cons_pair {
        out.push_str(cons);
        if let Some(&next) = chars.get(next_i)
            && is_in_block(next, base)
        {
            let next_off = next as u32 - base;
            if next_off == 0x4D {
                return next_i + 1;
            }
            if let Some(vowel) = iscii_matra(next_off, script) {
                out.push_str(vowel);
                next_i += 1;
                return next_i;
            }
        }
        let drop_a = script.drop_final_schwa
            && iscii_is_word_end(chars, next_i, base)
            && has_prior_word_letter(chars, i, base)
            && !prev_was_virama(chars, i, base);
        if !drop_a {
            out.push('a');
        }
        return next_i;
    }

    if let Some(vowel) = iscii_vowel(off, script) {
        out.push_str(vowel);
        return i + 1;
    }

    match off {
        0x02 => {
            out.push_str(iscii_anusvara_char(chars, i, base, script, lang));
            i + 1
        }
        0x03 => {
            out.push('h');
            i + 1
        }
        0x00 | 0x01 => {
            out.push('n');
            i + 1
        }
        0x66..=0x6F => {
            out.push((b'0' + (off - 0x66) as u8) as char);
            i + 1
        }
        _ => {
            if let Some(vowel) = iscii_matra(off, script) {
                out.push_str(vowel);
            } else if !matches!(off, 0x3C | 0x3D | 0x4D | 0x55 | 0x56) {
                out.push(ch);
            }
            i + 1
        }
    }
}

fn iscii_anusvara_char(
    chars: &[char],
    i: usize,
    base: u32,
    script: IsciiScript,
    lang: &str,
) -> &'static str {
    if script.anusvara_ng {
        return "ng";
    }
    let next = chars.get(i + 1).copied();
    if let Some(n) = next
        && is_in_block(n, base)
    {
        let next_off = n as u32 - base;
        let is_cons = iscii_consonant(next_off).is_some() || iscii_special_consonant(n).is_some();
        let is_labial = (0x2A..=0x2E).contains(&next_off);
        // Telugu anusvara is pronounced 'm' before ర, ల, వ, శ, ష, స, హ (e.g. ప్రపంచంలో -> prapanchamlo).
        if base == 0x0C00 && matches!(next_off, 0x30 | 0x32 | 0x35 | 0x36 | 0x37 | 0x38 | 0x39) {
            return "m";
        }
        if is_cons && !is_labial {
            return "n";
        }
        if is_labial {
            return "m";
        }
    }
    // Hindi uses nasalized 'n' at word end after e/ai/o/au (e.g. मैं -> main, हैं -> hain).
    if base == 0x0900
        && !lang.eq_ignore_ascii_case("mr")
        && !lang.eq_ignore_ascii_case("mr-Deva")
        && i > 0
        && is_in_block(chars[i - 1], base)
        && matches!(chars[i - 1] as u32 - base, 0x46..=0x48 | 0x4A..=0x4C)
    {
        return "n";
    }
    "m"
}

// ---------- Tamil (U+0B80..=U+0BFF) ----------

fn tamil_consonant(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0B95}' => "k",
        '\u{0B99}' => "ng",
        '\u{0B9A}' => "ch",
        '\u{0B9C}' => "j",
        '\u{0B9E}' => "ny",
        '\u{0B9F}' => "t",
        '\u{0BA3}' => "n",
        '\u{0BA4}' => "th",
        '\u{0BA8}' => "n",
        '\u{0BA9}' => "n",
        '\u{0BAA}' => "p",
        '\u{0BAE}' => "m",
        '\u{0BAF}' => "y",
        '\u{0BB0}' | '\u{0BB1}' => "r",
        '\u{0BB2}' | '\u{0BB3}' => "l",
        '\u{0BB4}' => "zh",
        '\u{0BB5}' => "v",
        '\u{0BB6}' | '\u{0BB7}' => "sh",
        '\u{0BB8}' => "s",
        '\u{0BB9}' => "h",
        _ => return None,
    })
}

fn tamil_matra(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0BBE}' => "aa",
        '\u{0BBF}' => "i",
        '\u{0BC0}' => "ee",
        '\u{0BC1}' => "u",
        '\u{0BC2}' => "oo",
        '\u{0BC6}' | '\u{0BC7}' => "e",
        '\u{0BC8}' => "ai",
        '\u{0BCA}' | '\u{0BCB}' => "o",
        '\u{0BCC}' => "au",
        _ => return None,
    })
}

fn tamil_vowel(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0B85}' => "a",
        '\u{0B86}' => "aa",
        '\u{0B87}' => "i",
        '\u{0B88}' => "ee",
        '\u{0B89}' => "u",
        '\u{0B8A}' => "oo",
        '\u{0B8E}' | '\u{0B8F}' => "e",
        '\u{0B90}' => "ai",
        '\u{0B92}' | '\u{0B93}' => "o",
        '\u{0B94}' => "au",
        _ => return None,
    })
}

fn romanize_tamil_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = chars[i];
    if let Some(cons) = tamil_consonant(ch) {
        out.push_str(cons);
        if let Some(&next) = chars.get(i + 1) {
            if next == '\u{0BCD}' {
                return i + 2;
            }
            if let Some(v) = tamil_matra(next) {
                out.push_str(v);
                return i + 2;
            }
        }
        out.push('a');
        return i + 1;
    }
    if let Some(v) = tamil_vowel(ch) {
        out.push_str(v);
    } else if let Some(v) = tamil_matra(ch) {
        out.push_str(v);
    } else if ch == '\u{0B83}' {
        out.push('h');
    } else if ch == '\u{0B82}' {
        out.push('m');
    } else if ('\u{0BE6}'..='\u{0BEF}').contains(&ch) {
        out.push((b'0' + (ch as u32 - 0x0BE6) as u8) as char);
    } else if !matches!(ch, '\u{0BCD}' | '\u{0BD7}') {
        out.push(ch);
    }
    i + 1
}

// ---------- Sinhala (U+0D80..=U+0DFF) ----------

fn sinhala_consonant(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0D9A}' => "k",
        '\u{0D9B}' => "kh",
        '\u{0D9C}' => "g",
        '\u{0D9D}' => "gh",
        '\u{0D9E}' => "ng",
        '\u{0D9F}' => "ng",
        '\u{0DA0}' => "ch",
        '\u{0DA1}' => "chh",
        '\u{0DA2}' => "j",
        '\u{0DA3}' => "jh",
        '\u{0DA4}' => "ny",
        '\u{0DA5}' => "jny",
        '\u{0DA6}' => "nj",
        '\u{0DA7}' => "t",
        '\u{0DA8}' => "th",
        '\u{0DA9}' => "d",
        '\u{0DAA}' => "dh",
        '\u{0DAB}' => "n",
        '\u{0DAC}' => "nd",
        '\u{0DAD}' => "t",
        '\u{0DAE}' => "th",
        '\u{0DAF}' => "d",
        '\u{0DB0}' => "dh",
        '\u{0DB1}' => "n",
        '\u{0DB3}' => "nd",
        '\u{0DB4}' => "p",
        '\u{0DB5}' => "ph",
        '\u{0DB6}' => "b",
        '\u{0DB7}' => "bh",
        '\u{0DB8}' => "m",
        '\u{0DB9}' => "mb",
        '\u{0DBA}' => "y",
        '\u{0DBB}' => "r",
        '\u{0DBD}' => "l",
        '\u{0DC0}' => "v",
        '\u{0DC1}' | '\u{0DC2}' => "sh",
        '\u{0DC3}' => "s",
        '\u{0DC4}' => "h",
        '\u{0DC5}' => "l",
        '\u{0DC6}' => "f",
        _ => return None,
    })
}

fn sinhala_vowel(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0D85}' => "a",
        '\u{0D86}' => "aa",
        '\u{0D87}' => "ae",
        '\u{0D88}' => "aae",
        '\u{0D89}' => "i",
        '\u{0D8A}' => "ee",
        '\u{0D8B}' => "u",
        '\u{0D8C}' => "oo",
        '\u{0D8D}' => "ru",
        '\u{0D8E}' => "roo",
        '\u{0D8F}' => "lu",
        '\u{0D90}' => "loo",
        '\u{0D91}' | '\u{0D92}' => "e",
        '\u{0D93}' => "ai",
        '\u{0D94}' | '\u{0D95}' => "o",
        '\u{0D96}' => "au",
        _ => return None,
    })
}

fn sinhala_matra(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{0DCF}' => "aa",
        '\u{0DD0}' => "ae",
        '\u{0DD1}' => "aae",
        '\u{0DD2}' => "i",
        '\u{0DD3}' => "ee",
        '\u{0DD4}' => "u",
        '\u{0DD6}' => "oo",
        '\u{0DD8}' => "ru",
        '\u{0DD9}' | '\u{0DDA}' => "e",
        '\u{0DDB}' => "ai",
        '\u{0DDC}' | '\u{0DDD}' => "o",
        '\u{0DDE}' => "au",
        '\u{0DF2}' => "roo",
        _ => return None,
    })
}

fn is_sinhala_labial(ch: char) -> bool {
    matches!(
        ch,
        '\u{0DB4}' | '\u{0DB5}' | '\u{0DB6}' | '\u{0DB7}' | '\u{0DB8}' | '\u{0DB9}' | '\u{0DC6}'
    )
}

fn romanize_sinhala_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = chars[i];
    if let Some(cons) = sinhala_consonant(ch) {
        out.push_str(cons);
        if let Some(&next) = chars.get(i + 1) {
            if next == '\u{0DCA}' {
                return i + 2;
            }
            if let Some(v) = sinhala_matra(next) {
                out.push_str(v);
                return i + 2;
            }
        }
        out.push('a');
        return i + 1;
    }
    if let Some(v) = sinhala_vowel(ch) {
        out.push_str(v);
    } else if let Some(v) = sinhala_matra(ch) {
        out.push_str(v);
    } else if ch == '\u{0D82}' {
        let nasal = match chars.get(i + 1).copied() {
            Some(n) if sinhala_consonant(n).is_some() && !is_sinhala_labial(n) => 'n',
            _ => 'm',
        };
        out.push(nasal);
    } else if ch == '\u{0D83}' {
        out.push('h');
    } else if ('\u{0DE6}'..='\u{0DEF}').contains(&ch) {
        out.push((b'0' + (ch as u32 - 0x0DE6) as u8) as char);
    } else if !matches!(ch, '\u{0DCA}' | '\u{0DDF}') {
        out.push(ch);
    }
    i + 1
}

// ---------- Cyrillic (U+0400..=U+04FF) ----------

fn romanize_cyrillic_char(chars: &[char], i: usize, lang: &str, out: &mut String) -> usize {
    let ch = chars[i];
    let lc = ch.to_lowercase().next().unwrap_or(ch);
    let is_uk = lang.eq_ignore_ascii_case("uk");
    let is_be = lang.eq_ignore_ascii_case("be");
    let is_bg = lang.eq_ignore_ascii_case("bg");

    let mapped = match lc {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' if is_uk || is_be => "h",
        'г' | 'ґ' => "g",
        'д' => "d",
        'е' => "e",
        'ё' => "yo",
        'є' => "ye",
        'ж' => "zh",
        'з' => "z",
        'и' if is_uk => "y",
        'и' | 'і' | 'ӣ' => "i",
        'ї' => "yi",
        'й' => "y",
        'к' => "k",
        'қ' => "q",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'ң' => "ng",
        'о' | 'ө' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' | 'ў' | 'ү' | 'ұ' | 'ӯ' => "u",
        'ф' => "f",
        'х' => "kh",
        'ҳ' | 'һ' => "h",
        'ц' => "ts",
        'ч' => "ch",
        'ҷ' | 'җ' => "j",
        'ш' => "sh",
        'щ' if is_bg => "sht",
        'щ' => "shch",
        'ъ' if is_bg => "a",
        'ъ' | 'ь' => "",
        'ы' => "y",
        'э' => "e",
        'ю' => "yu",
        'я' => "ya",
        'ә' => "a",
        'ғ' => "gh",
        'ҫ' => "th",
        'ҙ' => "dh",
        'ђ' => "dj",
        'ѓ' => "gj",
        'ј' => "j",
        'ќ' => "kj",
        'љ' => "lj",
        'њ' => "nj",
        'ѕ' | 'џ' => "dz",
        'ћ' => "c",
        _ => {
            out.push(ch);
            return i + 1;
        }
    };

    emit_cased(out, mapped, ch, chars.get(i + 1).copied());
    i + 1
}

// ---------- Greek (U+0370..=U+03FF) ----------

fn greek_lower_norm(ch: char) -> char {
    match ch.to_lowercase().next().unwrap_or(ch) {
        'ά' | 'ἀ' | 'ἁ' => 'α',
        'έ' | 'ἐ' | 'ἑ' => 'ε',
        'ή' | 'ἠ' | 'ἡ' => 'η',
        'ί' | 'ϊ' | 'ΐ' | 'ἰ' | 'ἱ' => 'ι',
        'ό' | 'ὀ' | 'ὁ' => 'ο',
        'ύ' | 'ϋ' | 'ΰ' | 'ὐ' | 'ὑ' => 'υ',
        'ώ' | 'ὠ' | 'ὡ' => 'ω',
        'ς' => 'σ',
        other => other,
    }
}

fn is_greek_word_start(chars: &[char], i: usize) -> bool {
    i == 0 || !('\u{0370}'..='\u{03FF}').contains(&chars[i - 1])
}

fn romanize_greek_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = chars[i];
    let lc = greek_lower_norm(ch);
    let next = chars.get(i + 1).copied();
    let next_lc = next.map(greek_lower_norm);

    if let Some(n) = next_lc {
        if lc == 'ο' && n == 'υ' {
            emit_cased(out, "ou", ch, chars.get(i + 2).copied());
            return i + 2;
        }
        if matches!(lc, 'α' | 'ε') && n == 'υ' {
            let v = match chars.get(i + 2).copied().map(greek_lower_norm) {
                Some('κ' | 'π' | 'τ' | 'φ' | 'χ' | 'θ' | 'σ' | 'ξ' | 'ψ') => "f",
                _ => "v",
            };
            let pair = if lc == 'α' {
                if v == "f" { "af" } else { "av" }
            } else if v == "f" {
                "ef"
            } else {
                "ev"
            };
            emit_cased(out, pair, ch, chars.get(i + 2).copied());
            return i + 2;
        }
        if lc == 'μ' && n == 'π' {
            let mapped = if is_greek_word_start(chars, i) {
                "b"
            } else {
                "mb"
            };
            emit_cased(out, mapped, ch, chars.get(i + 2).copied());
            return i + 2;
        }
        if lc == 'ν' && n == 'τ' {
            let mapped = if is_greek_word_start(chars, i) {
                "d"
            } else {
                "nd"
            };
            emit_cased(out, mapped, ch, chars.get(i + 2).copied());
            return i + 2;
        }
    }

    let mapped = match lc {
        'α' => "a",
        'β' => "v",
        'γ' => "g",
        'δ' => "d",
        'ε' => "e",
        'ζ' => "z",
        'η' | 'ι' => "i",
        'θ' => "th",
        'κ' => "k",
        'λ' => "l",
        'μ' => "m",
        'ν' => "n",
        'ξ' => "x",
        'ο' | 'ω' => "o",
        'π' => "p",
        'ρ' => "r",
        'σ' => "s",
        'τ' => "t",
        'υ' => "y",
        'φ' => "f",
        'χ' => "ch",
        'ψ' => "ps",
        _ => {
            out.push(ch);
            return i + 1;
        }
    };

    emit_cased(out, mapped, ch, next);
    i + 1
}

// ---------- Georgian (U+10A0..=U+10FF) ----------

fn romanize_georgian_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = chars[i];
    let mapped = match ch {
        'ა' => "a",
        'ბ' => "b",
        'გ' => "g",
        'დ' => "d",
        'ე' => "e",
        'ვ' => "v",
        'ზ' => "z",
        'თ' | 'ტ' => "t",
        'ი' => "i",
        'კ' | 'ქ' => "k",
        'ლ' => "l",
        'მ' => "m",
        'ნ' => "n",
        'ო' => "o",
        'პ' | 'ფ' => "p",
        'ჟ' => "zh",
        'რ' => "r",
        'ს' => "s",
        'უ' => "u",
        'ღ' => "gh",
        'ყ' => "q",
        'შ' => "sh",
        'ჩ' | 'ჭ' => "ch",
        'ც' | 'წ' => "ts",
        'ძ' => "dz",
        'ხ' => "kh",
        'ჯ' => "j",
        'ჰ' => "h",
        _ => {
            out.push(ch);
            return i + 1;
        }
    };
    out.push_str(mapped);
    i + 1
}

// ---------- Armenian (U+0530..=U+058F) ----------

fn romanize_armenian_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = chars[i];
    let cp = ch as u32;
    let is_upper = (0x0531..=0x0556).contains(&cp);
    let lc = if is_upper {
        char::from_u32(cp + 0x30).unwrap_or(ch)
    } else {
        ch
    };
    if lc == 'ո'
        && let Some(&next) = chars.get(i + 1)
        && matches!(next, 'ւ' | 'Ւ')
    {
        emit_cased(out, "u", ch, chars.get(i + 2).copied());
        return i + 2;
    }
    let mapped = match lc {
        'ա' => "a",
        'բ' => "b",
        'գ' => "g",
        'դ' => "d",
        'ե' | 'է' | 'ը' => "e",
        'զ' => "z",
        'թ' | 'տ' => "t",
        'ժ' => "zh",
        'ի' => "i",
        'լ' => "l",
        'խ' => "kh",
        'ծ' | 'ց' => "ts",
        'կ' | 'ք' => "k",
        'հ' => "h",
        'ձ' => "dz",
        'ղ' => "gh",
        'ճ' | 'չ' => "ch",
        'մ' => "m",
        'յ' => "y",
        'ն' => "n",
        'շ' => "sh",
        'ո' | 'օ' => "o",
        'պ' | 'փ' => "p",
        'ջ' => "j",
        'ռ' | 'ր' => "r",
        'ս' => "s",
        'վ' | 'ւ' => "v",
        'ֆ' => "f",
        'և' => "ev",
        _ => {
            out.push(ch);
            return i + 1;
        }
    };
    emit_cased(out, mapped, ch, chars.get(i + 1).copied());
    i + 1
}

// ---------- Korean Hangul (U+AC00..=U+D7AF) ----------

const HANGUL_CHO: [&str; 19] = [
    "g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t", "p",
    "h",
];
const HANGUL_JUNG: [&str; 21] = [
    "a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "wo", "we",
    "wi", "yu", "eu", "ui", "i",
];
const HANGUL_JONG: [&str; 28] = [
    "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p", "p",
    "t", "t", "ng", "t", "t", "k", "t", "p", "t",
];

fn romanize_hangul(ch: char) -> String {
    let idx = ch as u32 - 0xAC00;
    let cho = (idx / 588) as usize;
    let jung = ((idx % 588) / 28) as usize;
    let jong = (idx % 28) as usize;
    format!(
        "{}{}{}",
        HANGUL_CHO[cho], HANGUL_JUNG[jung], HANGUL_JONG[jong]
    )
}

// ---------- Japanese Kana (U+3040..=U+30FF) ----------

fn normalize_kana(ch: char) -> char {
    let cp = ch as u32;
    if (0x30A1..=0x30F6).contains(&cp) {
        char::from_u32(cp - 0x60).unwrap_or(ch)
    } else {
        ch
    }
}

fn kana_digraph(first: char, second: char) -> Option<&'static str> {
    Some(match (first, second) {
        ('き', 'ゃ') => "kya",
        ('き', 'ゅ') => "kyu",
        ('き', 'ょ') => "kyo",
        ('ぎ', 'ゃ') => "gya",
        ('ぎ', 'ゅ') => "gyu",
        ('ぎ', 'ょ') => "gyo",
        ('し', 'ゃ') => "sha",
        ('し', 'ゅ') => "shu",
        ('し', 'ょ') => "sho",
        ('じ', 'ゃ') => "ja",
        ('じ', 'ゅ') => "ju",
        ('じ', 'ょ') => "jo",
        ('ち', 'ゃ') => "cha",
        ('ち', 'ゅ') => "chu",
        ('ち', 'ょ') => "cho",
        ('ぢ', 'ゃ') => "ja",
        ('ぢ', 'ゅ') => "ju",
        ('ぢ', 'ょ') => "jo",
        ('に', 'ゃ') => "nya",
        ('に', 'ゅ') => "nyu",
        ('に', 'ょ') => "nyo",
        ('ひ', 'ゃ') => "hya",
        ('ひ', 'ゅ') => "hyu",
        ('ひ', 'ょ') => "hyo",
        ('び', 'ゃ') => "bya",
        ('び', 'ゅ') => "byu",
        ('び', 'ょ') => "byo",
        ('ぴ', 'ゃ') => "pya",
        ('ぴ', 'ゅ') => "pyu",
        ('ぴ', 'ょ') => "pyo",
        ('み', 'ゃ') => "mya",
        ('み', 'ゅ') => "myu",
        ('み', 'ょ') => "myo",
        ('り', 'ゃ') => "rya",
        ('り', 'ゅ') => "ryu",
        ('り', 'ょ') => "ryo",
        ('て', 'ぃ') => "ti",
        ('で', 'ぃ') => "di",
        ('ふ', 'ぁ') => "fa",
        ('ふ', 'ぃ') => "fi",
        ('ふ', 'ぇ') => "fe",
        ('ふ', 'ぉ') => "fo",
        _ => return None,
    })
}

fn kana_single(ch: char) -> Option<&'static str> {
    Some(match ch {
        'あ' | 'ぁ' => "a",
        'い' | 'ぃ' => "i",
        'う' | 'ぅ' => "u",
        'え' | 'ぇ' => "e",
        'お' | 'ぉ' => "o",
        'か' => "ka",
        'き' => "ki",
        'く' => "ku",
        'け' => "ke",
        'こ' => "ko",
        'が' => "ga",
        'ぎ' => "gi",
        'ぐ' => "gu",
        'げ' => "ge",
        'ご' => "go",
        'さ' => "sa",
        'し' => "shi",
        'す' => "su",
        'せ' => "se",
        'そ' => "so",
        'ざ' => "za",
        'じ' => "ji",
        'ず' => "zu",
        'ぜ' => "ze",
        'ぞ' => "zo",
        'た' => "ta",
        'ち' => "chi",
        'つ' => "tsu",
        'て' => "te",
        'と' => "to",
        'だ' => "da",
        'ぢ' => "ji",
        'づ' => "zu",
        'で' => "de",
        'ど' => "do",
        'な' => "na",
        'に' => "ni",
        'ぬ' => "nu",
        'ね' => "ne",
        'の' => "no",
        'は' => "ha",
        'ひ' => "hi",
        'ふ' => "fu",
        'へ' => "he",
        'ほ' => "ho",
        'ば' => "ba",
        'び' => "bi",
        'ぶ' => "bu",
        'べ' => "be",
        'ぼ' => "bo",
        'ぱ' => "pa",
        'ぴ' => "pi",
        'ぷ' => "pu",
        'ぺ' => "pe",
        'ぽ' => "po",
        'ま' => "ma",
        'み' => "mi",
        'む' => "mu",
        'め' => "me",
        'も' => "mo",
        'や' | 'ゃ' => "ya",
        'ゆ' | 'ゅ' => "yu",
        'よ' | 'ょ' => "yo",
        'ら' => "ra",
        'り' => "ri",
        'る' => "ru",
        'れ' => "re",
        'ろ' => "ro",
        'わ' | 'ゎ' => "wa",
        'ゐ' => "wi",
        'ゑ' => "we",
        'を' => "o",
        'ん' => "n",
        'ゔ' => "vu",
        _ => return None,
    })
}

fn romanize_kana_char(chars: &[char], i: usize, out: &mut String) -> usize {
    let ch = normalize_kana(chars[i]);

    // Prolonged sound mark repeats the last vowel.
    if ch == 'ー' {
        if let Some(last) = out.chars().next_back()
            && matches!(last, 'a' | 'i' | 'u' | 'e' | 'o')
        {
            out.push(last);
        }
        return i + 1;
    }

    // Sokuon (っ/ッ) geminates the following consonant.
    if ch == 'っ' {
        if let Some(&next_raw) = chars.get(i + 1) {
            let next = normalize_kana(next_raw);
            let syl = chars
                .get(i + 2)
                .copied()
                .and_then(|c| kana_digraph(next, normalize_kana(c)))
                .or_else(|| kana_single(next));
            if let Some(s) = syl {
                if s.starts_with("ch") {
                    out.push('t');
                } else if let Some(c) = s.chars().next()
                    && c.is_ascii_alphabetic()
                    && !matches!(c, 'a' | 'i' | 'u' | 'e' | 'o')
                {
                    out.push(c);
                }
            }
        }
        return i + 1;
    }

    if let Some(&next_raw) = chars.get(i + 1) {
        let next = normalize_kana(next_raw);
        if let Some(digraph) = kana_digraph(ch, next) {
            out.push_str(digraph);
            return i + 2;
        }
    }

    if let Some(syl) = kana_single(ch) {
        out.push_str(syl);
    } else {
        out.push(chars[i]);
    }
    i + 1
}

// ---------- Ethiopic / Amharic (U+1200..=U+137F) ----------

const ETHIOPIC_VOWELS: [&str; 7] = ["e", "u", "i", "a", "e", "", "o"];

const ETHIOPIC_ROWS: &[(u32, &str)] = &[
    (0x1200, "h"),
    (0x1208, "l"),
    (0x1210, "h"),
    (0x1218, "m"),
    (0x1220, "s"),
    (0x1228, "r"),
    (0x1230, "s"),
    (0x1238, "sh"),
    (0x1240, "q"),
    (0x1250, "q"),
    (0x1260, "b"),
    (0x1268, "v"),
    (0x1270, "t"),
    (0x1278, "ch"),
    (0x1280, "h"),
    (0x1290, "n"),
    (0x1298, "ny"),
    (0x12A0, ""),
    (0x12A8, "k"),
    (0x12B8, "h"),
    (0x12C8, "w"),
    (0x12D0, ""),
    (0x12D8, "z"),
    (0x12E0, "zh"),
    (0x12E8, "y"),
    (0x12F0, "d"),
    (0x1300, "j"),
    (0x1308, "g"),
    (0x1320, "t"),
    (0x1328, "ch"),
    (0x1330, "p"),
    (0x1338, "ts"),
    (0x1340, "ts"),
    (0x1348, "f"),
    (0x1350, "p"),
];

fn romanize_ethiopic_char(ch: char, out: &mut String) {
    let cp = ch as u32;
    match ch {
        '\u{1361}' => {
            out.push(' ');
            return;
        }
        '\u{1362}' => {
            out.push('.');
            return;
        }
        '\u{1363}' => {
            out.push(',');
            return;
        }
        '\u{1364}' => {
            out.push(';');
            return;
        }
        _ => {}
    }

    if let Some(&(base, cons)) = ETHIOPIC_ROWS.iter().find(|&&(b, _)| cp >= b && cp < b + 7) {
        let order = (cp - base) as usize;
        if cons.is_empty() {
            out.push_str(match order {
                0 | 3 => "a",
                1 => "u",
                2 => "i",
                4 | 5 => "e",
                _ => "o",
            });
        } else {
            out.push_str(cons);
            out.push_str(ETHIOPIC_VOWELS[order]);
        }
    } else if cp == 0x1248 || cp == 0x12B0 || cp == 0x1310 {
        out.push_str(match cp {
            0x1248 => "qwa",
            0x12B0 => "kwa",
            _ => "gwa",
        });
    } else {
        out.push(ch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indic_scripts_romanize_with_virama_anusvara_and_schwa_rules() {
        // Telugu
        assert_eq!(romanize_text("నమస్కారం", Some("te")), "namaskaaram");
        assert_eq!(romanize_text("ఎలా ఉన్నారు", Some("te")), "elaa unnaaru");
        assert_eq!(romanize_text("బాగున్నాను", Some("te")), "baagunnaanu");
        assert_eq!(romanize_text("ధన్యవాదాలు", Some("te")), "dhanyavaadaalu");
        assert_eq!(romanize_text("సంబంధం", Some("te")), "sambandham");
        assert_eq!(romanize_text("మంచిది", Some("te")), "manchidi");
        assert_eq!(romanize_text("హైదరాబాద్", Some("te")), "haidaraabaad");
        assert_eq!(
            romanize_text("తెలుగులో టైప్ చేయండి", Some("te")),
            "telugulo taip cheyandi"
        );
        assert_eq!(
            romanize_text("రాముడంతటి గొప్పవాడు ఈ ప్రపంచంలో లేనే లేడు.", Some("te")),
            "raamudantati goppavaadu ee prapanchamlo lene ledu."
        );
        // Telugu anusvara -> 'm' before ల, వ, ర, స, ష, శ, హ; keeps 'n' before other non-labials.
        assert_eq!(romanize_text("ప్రపంచంలో", Some("te")), "prapanchamlo");
        assert_eq!(romanize_text("సంవత్సరం", Some("te")), "samvatsaram");
        assert_eq!(romanize_text("సంరక్షణ", Some("te")), "samrakshana");
        assert_eq!(romanize_text("సంస్థ", Some("te")), "samstha");
        assert_eq!(romanize_text("వంశం", Some("te")), "vamsham");
        assert_eq!(romanize_text("సంశయం", Some("te")), "samshayam");
        assert_eq!(romanize_text("సంహారం", Some("te")), "samhaaram");
        assert_eq!(romanize_text("సంగీతం", Some("te")), "sangeetam");
        assert_eq!(romanize_text("అంతా", Some("te")), "antaa");
        // Other languages retain existing anusvara behavior before ల/వ/ర/స/ష/శ/హ.
        assert_eq!(romanize_text("ಸಂಸಾರ", Some("kn")), "sansaara");
        assert_eq!(romanize_text("संवाद", Some("hi")), "sanvaad");
        assert_eq!(romanize_text("౦౧౨౩", Some("te")), "0123");

        // Hindi (Devanagari, with word-final schwa deletion & nasalized 'n' endings)
        assert_eq!(romanize_text("नमस्कार", Some("hi")), "namaskaar");
        assert_eq!(romanize_text("भारत", Some("hi")), "bhaarat");
        assert_eq!(romanize_text("मैं", Some("hi")), "main");
        assert_eq!(romanize_text("हैं", Some("hi")), "hain");
        assert_eq!(romanize_text("नमस्ते", Some("hi")), "namaste");
        assert_eq!(romanize_text("मित्र", Some("hi")), "mitra");

        // Tamil
        assert_eq!(romanize_text("வணக்கம்", Some("ta")), "vanakkam");
        assert_eq!(romanize_text("தமிழ்", Some("ta")), "thamizh");
        assert_eq!(romanize_text("நன்றி", Some("ta")), "nanri");

        // Bengali, Kannada, Malayalam
        assert_eq!(romanize_text("বাংলা", Some("bn")), "baanglaa");
        assert_eq!(romanize_text("ನಮಸ್ಕಾರ", Some("kn")), "namaskaara");
        assert_eq!(romanize_text("മലയാളം", Some("ml")), "malayaalam");

        // Sinhala
        assert_eq!(romanize_text("ආයුබෝවන්", Some("si")), "aayubovan");
    }

    #[test]
    fn cyrillic_greek_georgian_and_armenian_romanize_cleanly() {
        assert_eq!(romanize_text("Привет, мир!", Some("ru")), "Privet, mir!");
        assert_eq!(romanize_text("Привіт, Київ!", Some("uk")), "Pryvit, Kyyiv!");
        assert_eq!(romanize_text("Гарно", Some("uk")), "Harno");
        assert_eq!(romanize_text("България", Some("bg")), "Balgariya");

        assert_eq!(romanize_text("Καλημέρα", Some("el")), "Kalimera");
        assert_eq!(romanize_text("Ευχαριστώ", Some("el")), "Efcharisto");
        assert_eq!(romanize_text("μπράβο", Some("el")), "bravo");

        assert_eq!(romanize_text("გამარჯობა", Some("ka")), "gamarjoba");
        assert_eq!(romanize_text("Բարև", Some("hy")), "Barev");
    }

    #[test]
    fn korean_japanese_kana_and_ethiopic_romanize_cleanly() {
        assert_eq!(romanize_text("안녕하세요", Some("ko")), "annyeonghaseyo");
        assert_eq!(romanize_text("한국어", Some("ko")), "hangukeo");

        assert_eq!(romanize_text("ありがとう", Some("ja-Hira")), "arigatou");
        assert_eq!(romanize_text("がっこう", Some("ja-Hira")), "gakkou");
        assert_eq!(romanize_text("カタカナ", Some("ja-Kana")), "katakana");
        assert_eq!(romanize_text("コーヒー", Some("ja-Kana")), "koohii");
        assert_eq!(romanize_text("まっちゃ", Some("ja-Hira")), "matcha");

        assert_eq!(romanize_text("ሰላም", Some("am")), "selam");
        assert_eq!(romanize_text("ኢትዮጵያ", Some("am")), "ityopya");
    }

    #[test]
    fn mixed_and_unsupported_scripts_preserve_untouched_text() {
        assert_eq!(romanize_text("Hello world!", Some("en")), "Hello world!");
        assert_eq!(romanize_text("నా name సాయి.", Some("te")), "naa name saayi.");
        assert_eq!(
            romanize_text("Привет, OpenAI! 안녕!", Some("ru")),
            "Privet, OpenAI! annyeong!"
        );
        // Unsupported scripts pass through verbatim.
        assert_eq!(romanize_text("مرحبا بالعالم", Some("ar")), "مرحبا بالعالم");
        assert_eq!(romanize_text("你好世界", Some("zh-Hans")), "你好世界");
        assert_eq!(romanize_text("東京のえき", Some("ja")), "東京noeki");
    }
}

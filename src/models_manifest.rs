use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};

pub const HF_MODELS_BASE_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/";

pub const VAD_PACK_FILE: &str = "silero_vad.onnx.gz";
pub const VAD_LOCAL_FILE: &str = "silero_vad.onnx";
pub const VAD_PACK_BYTES: u64 = 1_936_861;

pub const DEFAULT_LANGUAGE_CODE: &str = "en";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageEntry {
    /// Exact code expected by `tinyasr` (passed singly to `Session::new`).
    pub code: &'static str,
    /// Searchable English display name.
    pub name: &'static str,
    /// Native script label for display and search.
    pub native_name: &'static str,
    /// Remote compressed archive filename on Hugging Face.
    pub pack_file: &'static str,
    /// Local decompressed filename stored in `models/`.
    pub local_file: &'static str,
    /// Exact compressed download size in bytes from Hugging Face.
    pub pack_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDownload {
    pub pack_file: &'static str,
    pub local_file: &'static str,
    pub bytes: u64,
    /// All language codes unlocked once this pack is decompressed.
    pub unlocked_langs: Vec<&'static str>,
}

/// Complete catalog of TinyASR languages, script variants, and dialects,
/// mapped to their exact `.tzf.gz` archives and sizes from
/// `TelegramMessenger/TinyASR` (`models/`).
pub const LANGUAGES: &[LanguageEntry] = &[
    // en-ru-uk.tzf.gz (33,400,935 B)
    LanguageEntry {
        code: "en",
        name: "English",
        native_name: "English",
        pack_file: "en-ru-uk.tzf.gz",
        local_file: "en-ru-uk.tzf",
        pack_bytes: 33_400_935,
    },
    LanguageEntry {
        code: "ru",
        name: "Russian",
        native_name: "Русский",
        pack_file: "en-ru-uk.tzf.gz",
        local_file: "en-ru-uk.tzf",
        pack_bytes: 33_400_935,
    },
    LanguageEntry {
        code: "uk",
        name: "Ukrainian",
        native_name: "Українська",
        pack_file: "en-ru-uk.tzf.gz",
        local_file: "en-ru-uk.tzf",
        pack_bytes: 33_400_935,
    },
    // en-es-it-pt.tzf.gz (32,201,841 B)
    LanguageEntry {
        code: "es",
        name: "Spanish",
        native_name: "Español",
        pack_file: "en-es-it-pt.tzf.gz",
        local_file: "en-es-it-pt.tzf",
        pack_bytes: 32_201_841,
    },
    LanguageEntry {
        code: "it",
        name: "Italian",
        native_name: "Italiano",
        pack_file: "en-es-it-pt.tzf.gz",
        local_file: "en-es-it-pt.tzf",
        pack_bytes: 32_201_841,
    },
    LanguageEntry {
        code: "pt",
        name: "Portuguese",
        native_name: "Português",
        pack_file: "en-es-it-pt.tzf.gz",
        local_file: "en-es-it-pt.tzf",
        pack_bytes: 32_201_841,
    },
    // fr-de.tzf.gz (32,274,593 B)
    LanguageEntry {
        code: "fr",
        name: "French",
        native_name: "Français",
        pack_file: "fr-de.tzf.gz",
        local_file: "fr-de.tzf",
        pack_bytes: 32_274_593,
    },
    LanguageEntry {
        code: "de",
        name: "German",
        native_name: "Deutsch",
        pack_file: "fr-de.tzf.gz",
        local_file: "fr-de.tzf",
        pack_bytes: 32_274_593,
    },
    // zh.tzf.gz (37,248,428 B)
    LanguageEntry {
        code: "zh-Hans",
        name: "Chinese (Simplified)",
        native_name: "中文 (简体)",
        pack_file: "zh.tzf.gz",
        local_file: "zh.tzf",
        pack_bytes: 37_248_428,
    },
    LanguageEntry {
        code: "zh-Hant",
        name: "Chinese (Traditional)",
        native_name: "中文 (繁體)",
        pack_file: "zh.tzf.gz",
        local_file: "zh.tzf",
        pack_bytes: 37_248_428,
    },
    // yue.tzf.gz (39,728,127 B)
    LanguageEntry {
        code: "yue",
        name: "Cantonese",
        native_name: "廣東話",
        pack_file: "yue.tzf.gz",
        local_file: "yue.tzf",
        pack_bytes: 39_728_127,
    },
    // ja.tzf.gz (38,764,152 B)
    LanguageEntry {
        code: "ja",
        name: "Japanese (Standard)",
        native_name: "日本語",
        pack_file: "ja.tzf.gz",
        local_file: "ja.tzf",
        pack_bytes: 38_764_152,
    },
    LanguageEntry {
        code: "ja-Hira",
        name: "Japanese (Hiragana)",
        native_name: "日本語 (ひらがな)",
        pack_file: "ja.tzf.gz",
        local_file: "ja.tzf",
        pack_bytes: 38_764_152,
    },
    LanguageEntry {
        code: "ja-Kana",
        name: "Japanese (Katakana)",
        native_name: "日本語 (カタカナ)",
        pack_file: "ja.tzf.gz",
        local_file: "ja.tzf",
        pack_bytes: 38_764_152,
    },
    // ko.tzf.gz (37,771,646 B)
    LanguageEntry {
        code: "ko",
        name: "Korean",
        native_name: "한국어",
        pack_file: "ko.tzf.gz",
        local_file: "ko.tzf",
        pack_bytes: 37_771_646,
    },
    // hi-mr-ur.tzf.gz (31,845,582 B)
    LanguageEntry {
        code: "hi",
        name: "Hindi",
        native_name: "हिन्दी",
        pack_file: "hi-mr-ur.tzf.gz",
        local_file: "hi-mr-ur.tzf",
        pack_bytes: 31_845_582,
    },
    LanguageEntry {
        code: "hi-Deva",
        name: "Hindi (Pure Devanagari)",
        native_name: "हिन्दी (देवनागरी)",
        pack_file: "hi-mr-ur.tzf.gz",
        local_file: "hi-mr-ur.tzf",
        pack_bytes: 31_845_582,
    },
    LanguageEntry {
        code: "mr",
        name: "Marathi",
        native_name: "मराठी",
        pack_file: "hi-mr-ur.tzf.gz",
        local_file: "hi-mr-ur.tzf",
        pack_bytes: 31_845_582,
    },
    LanguageEntry {
        code: "mr-Deva",
        name: "Marathi (Pure Devanagari)",
        native_name: "मराठी (देवनागरी)",
        pack_file: "hi-mr-ur.tzf.gz",
        local_file: "hi-mr-ur.tzf",
        pack_bytes: 31_845_582,
    },
    LanguageEntry {
        code: "ur",
        name: "Urdu",
        native_name: "اردو",
        pack_file: "hi-mr-ur.tzf.gz",
        local_file: "hi-mr-ur.tzf",
        pack_bytes: 31_845_582,
    },
    // ta-te-kn-ml.tzf.gz (38,749,394 B)
    LanguageEntry {
        code: "ta",
        name: "Tamil",
        native_name: "தமிழ்",
        pack_file: "ta-te-kn-ml.tzf.gz",
        local_file: "ta-te-kn-ml.tzf",
        pack_bytes: 38_749_394,
    },
    LanguageEntry {
        code: "te",
        name: "Telugu",
        native_name: "తెలుగు",
        pack_file: "ta-te-kn-ml.tzf.gz",
        local_file: "ta-te-kn-ml.tzf",
        pack_bytes: 38_749_394,
    },
    LanguageEntry {
        code: "kn",
        name: "Kannada",
        native_name: "ಕನ್ನಡ",
        pack_file: "ta-te-kn-ml.tzf.gz",
        local_file: "ta-te-kn-ml.tzf",
        pack_bytes: 38_749_394,
    },
    LanguageEntry {
        code: "ml",
        name: "Malayalam",
        native_name: "മലയാളം",
        pack_file: "ta-te-kn-ml.tzf.gz",
        local_file: "ta-te-kn-ml.tzf",
        pack_bytes: 38_749_394,
    },
    // bn.tzf.gz (35,834,382 B) — dedicated Bengali model
    LanguageEntry {
        code: "bn",
        name: "Bengali",
        native_name: "বাংলা",
        pack_file: "bn.tzf.gz",
        local_file: "bn.tzf",
        pack_bytes: 35_834_382,
    },
    // gu-bn-pa-si-or-as.tzf.gz (38,290,793 B)
    LanguageEntry {
        code: "gu",
        name: "Gujarati",
        native_name: "ગુજરાતી",
        pack_file: "gu-bn-pa-si-or-as.tzf.gz",
        local_file: "gu-bn-pa-si-or-as.tzf",
        pack_bytes: 38_290_793,
    },
    LanguageEntry {
        code: "pa",
        name: "Punjabi",
        native_name: "ਪੰਜਾਬੀ",
        pack_file: "gu-bn-pa-si-or-as.tzf.gz",
        local_file: "gu-bn-pa-si-or-as.tzf",
        pack_bytes: 38_290_793,
    },
    LanguageEntry {
        code: "si",
        name: "Sinhala",
        native_name: "සිංහල",
        pack_file: "gu-bn-pa-si-or-as.tzf.gz",
        local_file: "gu-bn-pa-si-or-as.tzf",
        pack_bytes: 38_290_793,
    },
    LanguageEntry {
        code: "or",
        name: "Odia",
        native_name: "ଓଡ଼ିଆ",
        pack_file: "gu-bn-pa-si-or-as.tzf.gz",
        local_file: "gu-bn-pa-si-or-as.tzf",
        pack_bytes: 38_290_793,
    },
    LanguageEntry {
        code: "as",
        name: "Assamese",
        native_name: "অসমীয়া",
        pack_file: "gu-bn-pa-si-or-as.tzf.gz",
        local_file: "gu-bn-pa-si-or-as.tzf",
        pack_bytes: 38_290_793,
    },
    // ar.tzf.gz (31,288,180 B)
    LanguageEntry {
        code: "ar",
        name: "Arabic (Standard)",
        native_name: "العربية",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-EG",
        name: "Arabic (Egyptian)",
        native_name: "العربية (مصر)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-Levantine",
        name: "Arabic (Levantine)",
        native_name: "العربية (الشامية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-Gulf",
        name: "Arabic (Gulf)",
        native_name: "العربية (الخليجية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-IQ",
        name: "Arabic (Iraqi)",
        native_name: "العربية (العراقية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-MA",
        name: "Arabic (Moroccan)",
        native_name: "العربية (المغربية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-DZ",
        name: "Arabic (Algerian)",
        native_name: "العربية (الجزائرية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-TN",
        name: "Arabic (Tunisian)",
        native_name: "العربية (التونسية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-LY",
        name: "Arabic (Libyan)",
        native_name: "العربية (الليبية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-SD",
        name: "Arabic (Sudanese)",
        native_name: "العربية (السودانية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-YE",
        name: "Arabic (Yemeni)",
        native_name: "العربية (اليمنية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    LanguageEntry {
        code: "ar-MR",
        name: "Arabic (Mauritanian)",
        native_name: "العربية (الموريتانية)",
        pack_file: "ar.tzf.gz",
        local_file: "ar.tzf",
        pack_bytes: 31_288_180,
    },
    // fa.tzf.gz (35,815,690 B)
    LanguageEntry {
        code: "fa",
        name: "Persian",
        native_name: "فارسی",
        pack_file: "fa.tzf.gz",
        local_file: "fa.tzf",
        pack_bytes: 35_815_690,
    },
    // he.tzf.gz (37,799,563 B)
    LanguageEntry {
        code: "he",
        name: "Hebrew",
        native_name: "עברית",
        pack_file: "he.tzf.gz",
        local_file: "he.tzf",
        pack_bytes: 37_799_563,
    },
    // tr-az.tzf.gz (31,313,496 B)
    LanguageEntry {
        code: "tr",
        name: "Turkish",
        native_name: "Türkçe",
        pack_file: "tr-az.tzf.gz",
        local_file: "tr-az.tzf",
        pack_bytes: 31_313_496,
    },
    LanguageEntry {
        code: "az",
        name: "Azerbaijani",
        native_name: "Azərbaycan dili",
        pack_file: "tr-az.tzf.gz",
        local_file: "tr-az.tzf",
        pack_bytes: 31_313_496,
    },
    // id-ms.tzf.gz (31,307,736 B)
    LanguageEntry {
        code: "id",
        name: "Indonesian",
        native_name: "Bahasa Indonesia",
        pack_file: "id-ms.tzf.gz",
        local_file: "id-ms.tzf",
        pack_bytes: 31_307_736,
    },
    LanguageEntry {
        code: "ms",
        name: "Malay",
        native_name: "Bahasa Melayu",
        pack_file: "id-ms.tzf.gz",
        local_file: "id-ms.tzf",
        pack_bytes: 31_307_736,
    },
    // vi.tzf.gz (36,794,068 B)
    LanguageEntry {
        code: "vi",
        name: "Vietnamese",
        native_name: "Tiếng Việt",
        pack_file: "vi.tzf.gz",
        local_file: "vi.tzf",
        pack_bytes: 36_794_068,
    },
    // th-lo.tzf.gz (36,804,870 B)
    LanguageEntry {
        code: "th",
        name: "Thai",
        native_name: "ไทย",
        pack_file: "th-lo.tzf.gz",
        local_file: "th-lo.tzf",
        pack_bytes: 36_804_870,
    },
    LanguageEntry {
        code: "lo",
        name: "Lao",
        native_name: "ລາວ",
        pack_file: "th-lo.tzf.gz",
        local_file: "th-lo.tzf",
        pack_bytes: 36_804_870,
    },
    // en-km.tzf.gz (30,127,841 B)
    LanguageEntry {
        code: "km",
        name: "Khmer",
        native_name: "ខ្មែរ",
        pack_file: "en-km.tzf.gz",
        local_file: "en-km.tzf",
        pack_bytes: 30_127_841,
    },
    // my.tzf.gz (35,838,550 B)
    LanguageEntry {
        code: "my",
        name: "Burmese",
        native_name: "မြန်မာဘာသာ",
        pack_file: "my.tzf.gz",
        local_file: "my.tzf",
        pack_bytes: 35_838_550,
    },
    // nl-sv-no-da-is-af.tzf.gz (38,278,216 B)
    LanguageEntry {
        code: "nl",
        name: "Dutch",
        native_name: "Nederlands",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "sv",
        name: "Swedish",
        native_name: "Svenska",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "no-Bokmål",
        name: "Norwegian (Bokmål)",
        native_name: "Norsk bokmål",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "no-Nynorsk",
        name: "Norwegian (Nynorsk)",
        native_name: "Norsk nynorsk",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "da",
        name: "Danish",
        native_name: "Dansk",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "is",
        name: "Icelandic",
        native_name: "Íslenska",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    LanguageEntry {
        code: "af",
        name: "Afrikaans",
        native_name: "Afrikaans",
        pack_file: "nl-sv-no-da-is-af.tzf.gz",
        local_file: "nl-sv-no-da-is-af.tzf",
        pack_bytes: 38_278_216,
    },
    // pl-cs-sk.tzf.gz (31,813,763 B)
    LanguageEntry {
        code: "pl",
        name: "Polish",
        native_name: "Polski",
        pack_file: "pl-cs-sk.tzf.gz",
        local_file: "pl-cs-sk.tzf",
        pack_bytes: 31_813_763,
    },
    LanguageEntry {
        code: "cs",
        name: "Czech",
        native_name: "Čeština",
        pack_file: "pl-cs-sk.tzf.gz",
        local_file: "pl-cs-sk.tzf",
        pack_bytes: 31_813_763,
    },
    LanguageEntry {
        code: "sk",
        name: "Slovak",
        native_name: "Slovenčina",
        pack_file: "pl-cs-sk.tzf.gz",
        local_file: "pl-cs-sk.tzf",
        pack_bytes: 31_813_763,
    },
    // bg-sr-hr-bs-sl-mk.tzf.gz (36,792,910 B)
    LanguageEntry {
        code: "bg",
        name: "Bulgarian",
        native_name: "Български",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "sr",
        name: "Serbian (Cyrillic)",
        native_name: "Српски",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "sr_latn",
        name: "Serbian (Latin)",
        native_name: "Srpski (Latinica)",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "hr",
        name: "Croatian",
        native_name: "Hrvatski",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "bs",
        name: "Bosnian",
        native_name: "Bosanski",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "sl",
        name: "Slovenian",
        native_name: "Slovenščina",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    LanguageEntry {
        code: "mk",
        name: "Macedonian",
        native_name: "Македонски",
        pack_file: "bg-sr-hr-bs-sl-mk.tzf.gz",
        local_file: "bg-sr-hr-bs-sl-mk.tzf",
        pack_bytes: 36_792_910,
    },
    // hu-fi-et.tzf.gz (37,774,766 B)
    LanguageEntry {
        code: "hu",
        name: "Hungarian",
        native_name: "Magyar",
        pack_file: "hu-fi-et.tzf.gz",
        local_file: "hu-fi-et.tzf",
        pack_bytes: 37_774_766,
    },
    LanguageEntry {
        code: "fi",
        name: "Finnish",
        native_name: "Suomi",
        pack_file: "hu-fi-et.tzf.gz",
        local_file: "hu-fi-et.tzf",
        pack_bytes: 37_774_766,
    },
    LanguageEntry {
        code: "et",
        name: "Estonian",
        native_name: "Eesti",
        pack_file: "hu-fi-et.tzf.gz",
        local_file: "hu-fi-et.tzf",
        pack_bytes: 37_774_766,
    },
    // ro-sq.tzf.gz (36,809,390 B)
    LanguageEntry {
        code: "ro",
        name: "Romanian",
        native_name: "Română",
        pack_file: "ro-sq.tzf.gz",
        local_file: "ro-sq.tzf",
        pack_bytes: 36_809_390,
    },
    LanguageEntry {
        code: "sq",
        name: "Albanian",
        native_name: "Shqip",
        pack_file: "ro-sq.tzf.gz",
        local_file: "ro-sq.tzf",
        pack_bytes: 36_809_390,
    },
    // el.tzf.gz (35,845,004 B)
    LanguageEntry {
        code: "el",
        name: "Greek",
        native_name: "Ελληνικά",
        pack_file: "el.tzf.gz",
        local_file: "el.tzf",
        pack_bytes: 35_845_004,
    },
    // ka-hy.tzf.gz (36,813,389 B)
    LanguageEntry {
        code: "ka",
        name: "Georgian",
        native_name: "ქართული",
        pack_file: "ka-hy.tzf.gz",
        local_file: "ka-hy.tzf",
        pack_bytes: 36_813_389,
    },
    LanguageEntry {
        code: "hy",
        name: "Armenian",
        native_name: "Հայերեն",
        pack_file: "ka-hy.tzf.gz",
        local_file: "ka-hy.tzf",
        pack_bytes: 36_813_389,
    },
    // lt-lv.tzf.gz (36,807,639 B)
    LanguageEntry {
        code: "lt",
        name: "Lithuanian",
        native_name: "Lietuvių",
        pack_file: "lt-lv.tzf.gz",
        local_file: "lt-lv.tzf",
        pack_bytes: 36_807_639,
    },
    LanguageEntry {
        code: "lv",
        name: "Latvian",
        native_name: "Latviešu",
        pack_file: "lt-lv.tzf.gz",
        local_file: "lt-lv.tzf",
        pack_bytes: 36_807_639,
    },
    // be.tzf.gz (36,771,925 B)
    LanguageEntry {
        code: "be",
        name: "Belarusian",
        native_name: "Беларуская",
        pack_file: "be.tzf.gz",
        local_file: "be.tzf",
        pack_bytes: 36_771_925,
    },
    // uz.tzf.gz (34,192,838 B)
    LanguageEntry {
        code: "uz-Latn",
        name: "Uzbek (Latin)",
        native_name: "Oʻzbekcha",
        pack_file: "uz.tzf.gz",
        local_file: "uz.tzf",
        pack_bytes: 34_192_838,
    },
    LanguageEntry {
        code: "uz-Latin-Russian",
        name: "Uzbek (Mixed Latin/Russian)",
        native_name: "Oʻzbekcha (aralash)",
        pack_file: "uz.tzf.gz",
        local_file: "uz.tzf",
        pack_bytes: 34_192_838,
    },
    LanguageEntry {
        code: "uz-Cyrl",
        name: "Uzbek (Cyrillic)",
        native_name: "Ўзбекча",
        pack_file: "uz.tzf.gz",
        local_file: "uz.tzf",
        pack_bytes: 34_192_838,
    },
    // kk-ky.tzf.gz (37,766,858 B)
    LanguageEntry {
        code: "kk",
        name: "Kazakh",
        native_name: "Қазақша",
        pack_file: "kk-ky.tzf.gz",
        local_file: "kk-ky.tzf",
        pack_bytes: 37_766_858,
    },
    LanguageEntry {
        code: "ky",
        name: "Kyrgyz",
        native_name: "Кыргызча",
        pack_file: "kk-ky.tzf.gz",
        local_file: "kk-ky.tzf",
        pack_bytes: 37_766_858,
    },
    // ku.tzf.gz (36,787,158 B)
    LanguageEntry {
        code: "ku-Kurmanji",
        name: "Kurdish (Kurmanji)",
        native_name: "Kurmancî",
        pack_file: "ku.tzf.gz",
        local_file: "ku.tzf",
        pack_bytes: 36_787_158,
    },
    LanguageEntry {
        code: "ku-Sorani",
        name: "Kurdish (Sorani)",
        native_name: "کوردیی ناوەندی",
        pack_file: "ku.tzf.gz",
        local_file: "ku.tzf",
        pack_bytes: 36_787_158,
    },
    // tt-ba.tzf.gz (37,754,681 B)
    LanguageEntry {
        code: "tt",
        name: "Tatar",
        native_name: "Татарча",
        pack_file: "tt-ba.tzf.gz",
        local_file: "tt-ba.tzf",
        pack_bytes: 37_754_681,
    },
    LanguageEntry {
        code: "ba",
        name: "Bashkir",
        native_name: "Башҡортса",
        pack_file: "tt-ba.tzf.gz",
        local_file: "tt-ba.tzf",
        pack_bytes: 37_754_681,
    },
    // mn.tzf.gz (36,715,471 B)
    LanguageEntry {
        code: "mn",
        name: "Mongolian",
        native_name: "Монгол",
        pack_file: "mn.tzf.gz",
        local_file: "mn.tzf",
        pack_bytes: 36_715_471,
    },
    // tg.tzf.gz (36,742,394 B)
    LanguageEntry {
        code: "tg",
        name: "Tajik",
        native_name: "Тоҷикӣ",
        pack_file: "tg.tzf.gz",
        local_file: "tg.tzf",
        pack_bytes: 36_742_394,
    },
    // tk.tzf.gz (36,778,359 B)
    LanguageEntry {
        code: "tk",
        name: "Turkmen",
        native_name: "Türkmençe",
        pack_file: "tk.tzf.gz",
        local_file: "tk.tzf",
        pack_bytes: 36_778_359,
    },
    // am.tzf.gz (36,730,123 B)
    LanguageEntry {
        code: "am",
        name: "Amharic",
        native_name: "አማርኛ",
        pack_file: "am.tzf.gz",
        local_file: "am.tzf",
        pack_bytes: 36_730_123,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TypingSpeed {
    Fast,
    Natural,
    #[default]
    Slow,
}

impl TypingSpeed {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Natural, Self::Slow];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Natural => "Natural",
            Self::Slow => "Slow",
        }
    }

    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Fast => 0,
            Self::Natural => 1,
            Self::Slow => 2,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Fast,
            1 => Self::Natural,
            _ => Self::Slow,
        }
    }

    /// Per-character typing delays `(<=12, 13..=28, >28 pending chars)` in milliseconds.
    pub const fn delays_ms(self) -> (u64, u64, u64) {
        match self {
            Self::Fast => (16, 10, 5),
            Self::Natural => (32, 18, 9),
            Self::Slow => (50, 30, 16),
        }
    }
}

pub const DEFAULT_PASTE_FALLBACK_CHARS: usize = 120;

fn default_true() -> bool {
    true
}

fn default_paste_fallback_chars() -> usize {
    DEFAULT_PASTE_FALLBACK_CHARS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub active_language: Option<String>,
    #[serde(default)]
    pub installed_packs: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_enter_on_silence: bool,
    #[serde(default = "default_true")]
    pub remove_fillers: bool,
    #[serde(default = "default_true", alias = "romanize_telugu")]
    pub romanize_output: bool,
    #[serde(default)]
    pub typing_speed: TypingSpeed,
    /// Character threshold for transient `NSPasteboard` + `Cmd+V` fallback (`0` disables).
    #[serde(default = "default_paste_fallback_chars")]
    pub paste_fallback_chars: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_language: None,
            installed_packs: Vec::new(),
            auto_enter_on_silence: true,
            remove_fillers: true,
            romanize_output: true,
            typing_speed: TypingSpeed::Slow,
            paste_fallback_chars: DEFAULT_PASTE_FALLBACK_CHARS,
        }
    }
}

/// `~/Library/Application Support/Hush/`
pub fn app_support_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Library")
        .join("Application Support")
        .join("Hush")
}

/// `~/Library/Application Support/Hush/models/`
pub fn models_dir() -> PathBuf {
    app_support_dir().join("models")
}

/// `~/Library/Application Support/Hush/config.toml`
pub fn config_path() -> PathBuf {
    app_support_dir().join("config.toml")
}

pub fn load_config() -> AppConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> AppConfig {
    let Ok(text) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    toml::from_str(&text).unwrap_or_default()
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    save_config_to(&config_path(), cfg)
}

pub fn save_config_to(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let body = toml::to_string_pretty(cfg).map_err(|e| format!("serialize config: {e}"))?;
    fs::write(path, body).map_err(|e| format!("write config: {e}"))
}

pub fn find_language(code: &str) -> Option<&'static LanguageEntry> {
    LANGUAGES
        .iter()
        .find(|entry| entry.code.eq_ignore_ascii_case(code))
}

pub fn languages_in_pack(local_file: &str) -> Vec<&'static LanguageEntry> {
    LANGUAGES
        .iter()
        .filter(|entry| entry.local_file == local_file)
        .collect()
}

/// Returns true if the requested language's `.tzf` pack and `silero_vad.onnx` are present locally.
pub fn is_language_installed_in(dir: &Path, code: &str) -> bool {
    let Some(entry) = find_language(code) else {
        return false;
    };
    dir.join(entry.local_file).is_file() && dir.join(VAD_LOCAL_FILE).is_file()
}

pub fn is_pack_installed_in(dir: &Path, local_file: &str) -> bool {
    dir.join(local_file).is_file()
}

/// Returns all installed language entries (ordered as in `LANGUAGES`) for which the `.tzf` exists.
pub fn installed_languages_in(dir: &Path) -> Vec<&'static LanguageEntry> {
    if !dir.join(VAD_LOCAL_FILE).is_file() {
        return Vec::new();
    }
    LANGUAGES
        .iter()
        .filter(|entry| dir.join(entry.local_file).is_file())
        .collect()
}

/// Returns unique `.tzf` pack downloads required for `selected_codes`, deduplicated
/// by pack filename and skipping packs that are already installed on disk.
pub fn deduplicate_packs_for_download(dir: &Path, selected_codes: &[String]) -> Vec<PackDownload> {
    let mut seen: BTreeMap<&'static str, PackDownload> = BTreeMap::new();
    for code in selected_codes {
        let Some(entry) = find_language(code) else {
            continue;
        };
        if dir.join(entry.local_file).is_file() {
            continue;
        }
        seen.entry(entry.pack_file).or_insert_with(|| {
            let unlocked_langs = languages_in_pack(entry.local_file)
                .into_iter()
                .map(|e| e.code)
                .collect();
            PackDownload {
                pack_file: entry.pack_file,
                local_file: entry.local_file,
                bytes: entry.pack_bytes,
                unlocked_langs,
            }
        });
    }
    seen.into_values().collect()
}

/// Returns total compressed bytes (including `silero_vad.onnx.gz` if not yet installed)
/// for downloading the selected languages.
pub fn total_download_bytes(dir: &Path, selected_codes: &[String]) -> u64 {
    let packs_bytes: u64 = deduplicate_packs_for_download(dir, selected_codes)
        .into_iter()
        .map(|p| p.bytes)
        .sum();
    if packs_bytes == 0 || dir.join(VAD_LOCAL_FILE).is_file() {
        packs_bytes
    } else {
        packs_bytes + VAD_PACK_BYTES
    }
}

/// Format bytes as human-readable MB (decimal, matching Hugging Face / macOS Finder).
pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub file: String,
    pub stage: DownloadStage,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub overall_done: u64,
    pub overall_total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStage {
    Downloading,
    Decompressing,
    Done,
}

/// Download `silero_vad.onnx.gz` (if missing) and all deduplicated `.tzf.gz` packs
/// needed for `selected_codes`, gunzip them into `dir`, delete the `.gz` files,
/// and update `config.toml`.
pub fn download_selected_languages(
    selected_codes: &[String],
    mut on_progress: impl FnMut(DownloadProgress),
) -> Result<AppConfig, String> {
    let dir = models_dir();
    let cfg_path = config_path();
    download_selected_languages_to(&dir, &cfg_path, selected_codes, &mut on_progress)
}

pub fn download_selected_languages_to(
    dir: &Path,
    cfg_path: &Path,
    selected_codes: &[String],
    on_progress: &mut impl FnMut(DownloadProgress),
) -> Result<AppConfig, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create models dir: {e}"))?;

    let packs = deduplicate_packs_for_download(dir, selected_codes);
    let need_vad = !dir.join(VAD_LOCAL_FILE).is_file();

    let mut queue: Vec<(&str, &str, u64)> = Vec::new();
    if need_vad {
        queue.push((VAD_PACK_FILE, VAD_LOCAL_FILE, VAD_PACK_BYTES));
    }
    for pack in &packs {
        queue.push((pack.pack_file, pack.local_file, pack.bytes));
    }

    let overall_total: u64 = queue.iter().map(|(_, _, b)| *b).sum();
    let mut overall_done: u64 = 0;

    if !queue.is_empty() {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .build()
            .new_agent();

        for (remote_file, local_file, expected_bytes) in queue {
            let url = format!("{HF_MODELS_BASE_URL}{remote_file}");
            let gz_path = dir.join(remote_file);
            let final_path = dir.join(local_file);
            let tmp_path = dir.join(format!("{local_file}.tmp"));

            let mut resp = agent
                .get(&url)
                .call()
                .map_err(|e| format!("download {remote_file}: {e}"))?;

            let content_len = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(expected_bytes);

            let mut gz_file =
                File::create(&gz_path).map_err(|e| format!("create {}: {e}", gz_path.display()))?;
            let mut reader = resp.body_mut().as_reader();
            let mut buf = [0u8; 64 * 1024];
            let mut file_done: u64 = 0;

            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("read {remote_file}: {e}"))?;
                if n == 0 {
                    break;
                }
                gz_file
                    .write_all(&buf[..n])
                    .map_err(|e| format!("write {}: {e}", gz_path.display()))?;
                file_done += n as u64;
                on_progress(DownloadProgress {
                    file: remote_file.to_string(),
                    stage: DownloadStage::Downloading,
                    bytes_done: file_done,
                    bytes_total: content_len,
                    overall_done: overall_done + file_done.min(expected_bytes),
                    overall_total,
                });
            }
            gz_file
                .flush()
                .map_err(|e| format!("flush {}: {e}", gz_path.display()))?;
            drop(gz_file);

            on_progress(DownloadProgress {
                file: local_file.to_string(),
                stage: DownloadStage::Decompressing,
                bytes_done: file_done,
                bytes_total: content_len,
                overall_done: overall_done + expected_bytes,
                overall_total,
            });

            // Decompress .gz into temp file, then atomically rename and delete .gz.
            let res = gunzip_file(&gz_path, &tmp_path).and_then(|_| {
                fs::rename(&tmp_path, &final_path)
                    .map_err(|e| format!("rename {}: {e}", final_path.display()))
            });
            let _ = fs::remove_file(&gz_path);
            if let Err(err) = res {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }

            overall_done += expected_bytes;
            on_progress(DownloadProgress {
                file: local_file.to_string(),
                stage: DownloadStage::Done,
                bytes_done: content_len,
                bytes_total: content_len,
                overall_done,
                overall_total,
            });
        }
    }

    let mut cfg = load_config_from(cfg_path);
    cfg.installed_packs = sync_installed_packs(dir);
    if cfg
        .active_language
        .as_deref()
        .is_none_or(|c| !is_language_installed_in(dir, c))
    {
        cfg.active_language = selected_codes
            .iter()
            .find(|c| is_language_installed_in(dir, c))
            .cloned()
            .or_else(|| {
                installed_languages_in(dir)
                    .first()
                    .map(|e| e.code.to_string())
            });
    }
    save_config_to(cfg_path, &cfg)?;
    Ok(cfg)
}

/// Remove a `.tzf` pack from disk and update `config.toml`.
pub fn remove_pack(local_file: &str) -> Result<AppConfig, String> {
    let dir = models_dir();
    let cfg_path = config_path();
    remove_pack_from(&dir, &cfg_path, local_file)
}

pub fn remove_pack_from(
    dir: &Path,
    cfg_path: &Path,
    local_file: &str,
) -> Result<AppConfig, String> {
    let path = dir.join(local_file);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
    }
    let mut cfg = load_config_from(cfg_path);
    cfg.installed_packs = sync_installed_packs(dir);
    if cfg
        .active_language
        .as_deref()
        .is_some_and(|c| !is_language_installed_in(dir, c))
    {
        cfg.active_language = installed_languages_in(dir)
            .first()
            .map(|e| e.code.to_string());
    }
    save_config_to(cfg_path, &cfg)?;
    Ok(cfg)
}

pub fn sync_installed_packs(dir: &Path) -> Vec<String> {
    let mut installed = BTreeSet::new();
    for entry in LANGUAGES {
        if dir.join(entry.local_file).is_file() {
            installed.insert(entry.local_file.to_string());
        }
    }
    installed.into_iter().collect()
}

fn gunzip_file(gz_path: &Path, out_path: &Path) -> Result<(), String> {
    let input = File::open(gz_path).map_err(|e| format!("open {}: {e}", gz_path.display()))?;
    let mut decoder = GzDecoder::new(input);
    let mut output =
        File::create(out_path).map_err(|e| format!("create {}: {e}", out_path.display()))?;
    std::io::copy(&mut decoder, &mut output)
        .map_err(|e| format!("decompress {}: {e}", gz_path.display()))?;
    output
        .flush()
        .map_err(|e| format!("flush {}: {e}", out_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_consistency_and_unique_codes() {
        let mut codes = BTreeSet::new();
        let mut pack_sizes: BTreeMap<&str, u64> = BTreeMap::new();
        for entry in LANGUAGES {
            assert!(
                codes.insert(entry.code),
                "duplicate language code: {}",
                entry.code
            );
            assert_eq!(
                entry.pack_file.strip_suffix(".gz"),
                Some(entry.local_file),
                "mismatched pack/local filename for {}",
                entry.code
            );
            assert!(entry.pack_bytes > 10_000_000);
            if let Some(&prev) = pack_sizes.get(entry.pack_file) {
                assert_eq!(
                    prev, entry.pack_bytes,
                    "size mismatch in {}",
                    entry.pack_file
                );
            } else {
                pack_sizes.insert(entry.pack_file, entry.pack_bytes);
            }
        }
        assert!(codes.contains("en"));
        assert!(codes.contains("te"));
        assert!(codes.contains("hi"));
        assert_eq!(find_language("te").unwrap().pack_file, "ta-te-kn-ml.tzf.gz");
    }

    #[test]
    fn dravidian_pack_deduplicates_all_four_languages() {
        let tmp = std::env::temp_dir().join(format!("hush-manifest-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let selected = vec![
            "ta".to_string(),
            "te".to_string(),
            "kn".to_string(),
            "ml".to_string(),
        ];
        let packs = deduplicate_packs_for_download(&tmp, &selected);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].pack_file, "ta-te-kn-ml.tzf.gz");
        assert_eq!(packs[0].unlocked_langs, vec!["ta", "te", "kn", "ml"]);
        assert_eq!(
            total_download_bytes(&tmp, &selected),
            38_749_394 + VAD_PACK_BYTES
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn config_roundtrip_works() {
        let tmp = std::env::temp_dir().join(format!("hush-cfg-test-{}", std::process::id()));
        let cfg_file = tmp.join("config.toml");
        let cfg = AppConfig {
            active_language: Some("te".into()),
            installed_packs: vec!["ta-te-kn-ml.tzf".into()],
            auto_enter_on_silence: false,
            remove_fillers: false,
            romanize_output: false,
            typing_speed: TypingSpeed::Fast,
            paste_fallback_chars: 90,
        };
        save_config_to(&cfg_file, &cfg).unwrap();
        let raw = fs::read_to_string(&cfg_file).unwrap();
        assert!(raw.contains("typing_speed = \"fast\""));
        assert!(raw.contains("romanize_output = false"));
        assert!(raw.contains("paste_fallback_chars = 90"));
        let loaded = load_config_from(&cfg_file);
        assert_eq!(loaded.active_language.as_deref(), Some("te"));
        assert_eq!(loaded.installed_packs, vec!["ta-te-kn-ml.tzf"]);
        assert!(!loaded.auto_enter_on_silence);
        assert!(!loaded.remove_fillers);
        assert!(!loaded.romanize_output);
        assert_eq!(loaded.typing_speed, TypingSpeed::Fast);
        assert_eq!(loaded.paste_fallback_chars, 90);

        // Legacy key alias `romanize_telugu` still deserializes into `romanize_output`.
        fs::write(
            &cfg_file,
            "active_language = \"te\"\ninstalled_packs = []\nromanize_telugu = false\n",
        )
        .unwrap();
        assert!(!load_config_from(&cfg_file).romanize_output);

        // Verify natural preset roundtrips too.
        let natural = AppConfig {
            typing_speed: TypingSpeed::Natural,
            ..cfg
        };
        save_config_to(&cfg_file, &natural).unwrap();
        assert_eq!(
            load_config_from(&cfg_file).typing_speed,
            TypingSpeed::Natural
        );

        // Existing configs without new keys default toggles to true and typing_speed to slow.
        fs::write(
            &cfg_file,
            "active_language = \"en\"\ninstalled_packs = []\n",
        )
        .unwrap();
        let legacy = load_config_from(&cfg_file);
        assert!(legacy.auto_enter_on_silence);
        assert!(legacy.remove_fillers);
        assert!(legacy.romanize_output);
        assert_eq!(legacy.typing_speed, TypingSpeed::Slow);
        assert_eq!(legacy.paste_fallback_chars, DEFAULT_PASTE_FALLBACK_CHARS);
        assert_eq!(TypingSpeed::Fast.delays_ms(), (16, 10, 5));
        assert_eq!(TypingSpeed::Natural.delays_ms(), (32, 18, 9));
        assert_eq!(TypingSpeed::Slow.delays_ms(), (50, 30, 16));
        let _ = fs::remove_dir_all(&tmp);
    }
}

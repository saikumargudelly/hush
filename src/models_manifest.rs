use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};

pub const HF_MODELS_BASE_URL: &str = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/7a22af6ecb5b28aab96afb92be6b528b079a4d7d/models/";

pub const VAD_PACK_FILE: &str = "silero_vad.onnx.gz";
pub const VAD_LOCAL_FILE: &str = "silero_vad.onnx";
pub const VAD_PACK_BYTES: u64 = 1_936_861;
pub const VAD_PACK_SHA256: &str =
    "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13";

/// Verified lowercase SHA-256 digests (`lfs.oid`) for all 37 `.tzf.gz` archives
/// at the pinned `TelegramMessenger/TinyASR` commit above.
const PACK_SHA256: &[(&str, &str)] = &[
    (
        "am.tzf.gz",
        "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827",
    ),
    (
        "ar.tzf.gz",
        "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3",
    ),
    (
        "be.tzf.gz",
        "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744",
    ),
    (
        "bg-sr-hr-bs-sl-mk.tzf.gz",
        "5a0818f88129b4ca15a6e5684901329a056661d9b8b8025d69ac8bb242d9d189",
    ),
    (
        "bn.tzf.gz",
        "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791",
    ),
    (
        "el.tzf.gz",
        "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361",
    ),
    (
        "en-es-it-pt.tzf.gz",
        "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20",
    ),
    (
        "en-km.tzf.gz",
        "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590",
    ),
    (
        "en-ru-uk.tzf.gz",
        "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
    ),
    (
        "fa.tzf.gz",
        "88dce8f9af55e337f325834222808017fe5764a35e5a8ac52375b4779808e71f",
    ),
    (
        "fr-de.tzf.gz",
        "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226",
    ),
    (
        "gu-bn-pa-si-or-as.tzf.gz",
        "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d",
    ),
    (
        "he.tzf.gz",
        "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365",
    ),
    (
        "hi-mr-ur.tzf.gz",
        "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed",
    ),
    (
        "hu-fi-et.tzf.gz",
        "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353",
    ),
    (
        "id-ms.tzf.gz",
        "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac",
    ),
    (
        "ja.tzf.gz",
        "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7",
    ),
    (
        "ka-hy.tzf.gz",
        "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b",
    ),
    (
        "kk-ky.tzf.gz",
        "9af0bc3bb49824d7c5e02a9f81118b19d5d8984af75479a8ab18e8e0ccc7bd12",
    ),
    (
        "ko.tzf.gz",
        "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0",
    ),
    (
        "ku.tzf.gz",
        "142e1985f19571e75761fecd7d40d27d67f6c21090e4245cdebbb28205b08ae8",
    ),
    (
        "lt-lv.tzf.gz",
        "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991",
    ),
    (
        "mn.tzf.gz",
        "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295",
    ),
    (
        "my.tzf.gz",
        "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce",
    ),
    (
        "nl-sv-no-da-is-af.tzf.gz",
        "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234",
    ),
    (
        "pl-cs-sk.tzf.gz",
        "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd",
    ),
    (
        "ro-sq.tzf.gz",
        "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91",
    ),
    (
        "ta-te-kn-ml.tzf.gz",
        "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853",
    ),
    (
        "tg.tzf.gz",
        "362f72d70df36b7c7dfeb78b440165d2c3035468dcb39eed0997aa371ebe2f69",
    ),
    (
        "th-lo.tzf.gz",
        "0293cfe94a3a344c308365e348570427d6436f7bcc737da961d69eedc4c2b7d8",
    ),
    (
        "tk.tzf.gz",
        "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967",
    ),
    (
        "tr-az.tzf.gz",
        "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78",
    ),
    (
        "tt-ba.tzf.gz",
        "3417ec872ce7cd9fff0935534a01d788d05b66d5c3e1b6c84f2b46d020442052",
    ),
    (
        "uz.tzf.gz",
        "28593eb4d94907077162a508c3953913e25ee1ae7e1c49888812e86e4a955546",
    ),
    (
        "vi.tzf.gz",
        "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe",
    ),
    (
        "yue.tzf.gz",
        "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e",
    ),
    (
        "zh.tzf.gz",
        "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59",
    ),
];

pub fn pack_sha256(pack_file: &str) -> Option<&'static str> {
    if pack_file == VAD_PACK_FILE {
        return Some(VAD_PACK_SHA256);
    }
    PACK_SHA256
        .iter()
        .find_map(|&(name, hash)| (name == pack_file).then_some(hash))
}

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
    #[serde(default = "default_true")]
    pub auto_punctuation: bool,
    /// Opt-in native-script English loanword normalization (`src/loanwords.rs`, default `false`).
    #[serde(default)]
    pub builtin_loanwords: bool,
    /// Character threshold for transient `NSPasteboard` + `Cmd+V` fallback (`0` disables).
    #[serde(default = "default_paste_fallback_chars")]
    pub paste_fallback_chars: usize,
    /// Stable `cpal::DeviceId` string (`"coreaudio:<uid>"`); `None` = Auto (prefer built-in over Bluetooth).
    #[serde(default)]
    pub input_device_id: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_language: None,
            installed_packs: Vec::new(),
            auto_enter_on_silence: true,
            remove_fillers: true,
            romanize_output: true,
            auto_punctuation: true,
            builtin_loanwords: false,
            paste_fallback_chars: DEFAULT_PASTE_FALLBACK_CHARS,
            input_device_id: None,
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
            let expected_sha256 = pack_sha256(remote_file)
                .ok_or_else(|| format!("missing SHA-256 digest for {remote_file}"))?;
            let url = format!("{HF_MODELS_BASE_URL}{remote_file}");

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

            let mut reader = resp.body_mut().as_reader();
            download_and_verify_from_reader(
                &mut reader,
                dir,
                &PackTransfer {
                    remote_file,
                    local_file,
                    expected_bytes,
                    content_len,
                    expected_sha256,
                    overall_done,
                    overall_total,
                },
                on_progress,
            )?;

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

const CC_SHA256_DIGEST_LENGTH: usize = 32;

#[repr(C)]
struct CCSha256Ctx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn CC_SHA256_Init(c: *mut CCSha256Ctx) -> std::ffi::c_int;
    fn CC_SHA256_Update(
        c: *mut CCSha256Ctx,
        data: *const std::ffi::c_void,
        len: u32,
    ) -> std::ffi::c_int;
    fn CC_SHA256_Final(md: *mut u8, c: *mut CCSha256Ctx) -> std::ffi::c_int;
}

struct Sha256Hasher {
    ctx: CCSha256Ctx,
}

impl Sha256Hasher {
    fn new() -> Self {
        let mut ctx = CCSha256Ctx {
            count: [0; 2],
            hash: [0; 8],
            wbuf: [0; 16],
        };
        #[cfg(target_os = "macos")]
        unsafe {
            CC_SHA256_Init(&mut ctx);
        }
        Self { ctx }
    }

    fn update(&mut self, bytes: &[u8]) {
        #[cfg(target_os = "macos")]
        for chunk in bytes.chunks(u32::MAX as usize) {
            unsafe {
                CC_SHA256_Update(
                    &mut self.ctx,
                    chunk.as_ptr() as *const std::ffi::c_void,
                    chunk.len() as u32,
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = bytes;
    }

    fn finish_hex(mut self) -> String {
        let mut digest = [0u8; CC_SHA256_DIGEST_LENGTH];
        #[cfg(target_os = "macos")]
        unsafe {
            CC_SHA256_Final(digest.as_mut_ptr(), &mut self.ctx);
        }
        let mut hex = String::with_capacity(CC_SHA256_DIGEST_LENGTH * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

fn verify_sha256(expected: &str, actual: &str, remote_file: &str) -> Result<(), String> {
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch for {remote_file}: expected {expected}, got {actual}"
        ))
    }
}

struct PackTransfer<'a> {
    remote_file: &'a str,
    local_file: &'a str,
    expected_bytes: u64,
    content_len: u64,
    expected_sha256: &'a str,
    overall_done: u64,
    overall_total: u64,
}

fn download_and_verify_from_reader<R: Read>(
    reader: &mut R,
    dir: &Path,
    spec: &PackTransfer<'_>,
    on_progress: &mut impl FnMut(DownloadProgress),
) -> Result<(), String> {
    let gz_path = dir.join(spec.remote_file);
    let final_path = dir.join(spec.local_file);
    let tmp_path = dir.join(format!("{}.tmp", spec.local_file));

    let mut gz_file =
        File::create(&gz_path).map_err(|e| format!("create {}: {e}", gz_path.display()))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut file_done: u64 = 0;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(gz_file);
                let _ = fs::remove_file(&gz_path);
                return Err(format!("read {}: {e}", spec.remote_file));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = gz_file.write_all(&buf[..n]) {
            drop(gz_file);
            let _ = fs::remove_file(&gz_path);
            return Err(format!("write {}: {e}", gz_path.display()));
        }
        hasher.update(&buf[..n]);
        file_done += n as u64;
        on_progress(DownloadProgress {
            file: spec.remote_file.to_string(),
            stage: DownloadStage::Downloading,
            bytes_done: file_done,
            bytes_total: spec.content_len,
            overall_done: spec.overall_done + file_done.min(spec.expected_bytes),
            overall_total: spec.overall_total,
        });
    }
    if let Err(e) = gz_file.flush() {
        drop(gz_file);
        let _ = fs::remove_file(&gz_path);
        return Err(format!("flush {}: {e}", gz_path.display()));
    }
    drop(gz_file);

    let actual_sha256 = hasher.finish_hex();
    if let Err(err) = verify_sha256(spec.expected_sha256, &actual_sha256, spec.remote_file) {
        let _ = fs::remove_file(&gz_path);
        return Err(err);
    }

    on_progress(DownloadProgress {
        file: spec.local_file.to_string(),
        stage: DownloadStage::Decompressing,
        bytes_done: file_done,
        bytes_total: spec.content_len,
        overall_done: spec.overall_done + spec.expected_bytes,
        overall_total: spec.overall_total,
    });

    // Decompress verified .gz into temp file, then atomically rename and delete .gz.
    let res = gunzip_file(&gz_path, &tmp_path).and_then(|_| {
        fs::rename(&tmp_path, &final_path)
            .map_err(|e| format!("rename {}: {e}", final_path.display()))
    });
    let _ = fs::remove_file(&gz_path);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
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
            auto_punctuation: false,
            builtin_loanwords: false,
            paste_fallback_chars: 90,
            input_device_id: Some("coreaudio:test-uid-123".into()),
        };
        save_config_to(&cfg_file, &cfg).unwrap();
        let raw = fs::read_to_string(&cfg_file).unwrap();
        assert!(!raw.contains("typing_speed"));
        assert!(raw.contains("romanize_output = false"));
        assert!(raw.contains("auto_punctuation = false"));
        assert!(raw.contains("paste_fallback_chars = 90"));
        assert!(raw.contains("input_device_id = \"coreaudio:test-uid-123\""));
        let loaded = load_config_from(&cfg_file);
        assert_eq!(
            loaded.input_device_id.as_deref(),
            Some("coreaudio:test-uid-123")
        );
        assert_eq!(loaded.active_language.as_deref(), Some("te"));
        assert_eq!(loaded.installed_packs, vec!["ta-te-kn-ml.tzf"]);
        assert!(!loaded.auto_enter_on_silence);
        assert!(!loaded.remove_fillers);
        assert!(!loaded.romanize_output);
        assert!(!loaded.auto_punctuation);
        assert_eq!(loaded.paste_fallback_chars, 90);

        // Legacy key alias `romanize_telugu` still deserializes into `romanize_output`.
        fs::write(
            &cfg_file,
            "active_language = \"te\"\ninstalled_packs = []\nromanize_telugu = false\n",
        )
        .unwrap();
        assert!(!load_config_from(&cfg_file).romanize_output);

        // Legacy configs containing removed `typing_speed` still load without resetting other keys.
        fs::write(
            &cfg_file,
            r#"active_language = "te"
installed_packs = ["ta-te-kn-ml.tzf"]
auto_enter_on_silence = false
remove_fillers = false
romanize_output = false
typing_speed = "slow"
paste_fallback_chars = 60
"#,
        )
        .unwrap();
        let with_old_speed = load_config_from(&cfg_file);
        assert_eq!(with_old_speed.active_language.as_deref(), Some("te"));
        assert_eq!(with_old_speed.installed_packs, vec!["ta-te-kn-ml.tzf"]);
        assert!(!with_old_speed.auto_enter_on_silence);
        assert!(!with_old_speed.remove_fillers);
        assert!(!with_old_speed.romanize_output);
        assert_eq!(with_old_speed.paste_fallback_chars, 60);

        // Existing configs without newer keys default toggles to true and paste_fallback_chars to 120.
        fs::write(
            &cfg_file,
            "active_language = \"en\"\ninstalled_packs = []\n",
        )
        .unwrap();
        let legacy = load_config_from(&cfg_file);
        assert!(legacy.auto_enter_on_silence);
        assert!(legacy.remove_fillers);
        assert!(legacy.romanize_output);
        assert!(legacy.auto_punctuation);
        assert_eq!(legacy.paste_fallback_chars, DEFAULT_PASTE_FALLBACK_CHARS);
        let _ = fs::remove_dir_all(&tmp);
    }

    fn is_lower_hex_sha256(s: &str) -> bool {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn manifest_sha256_entries_are_complete_and_valid() {
        assert!(is_lower_hex_sha256(VAD_PACK_SHA256));
        assert_eq!(pack_sha256(VAD_PACK_FILE), Some(VAD_PACK_SHA256));
        let manifest_packs: BTreeSet<&str> = LANGUAGES.iter().map(|e| e.pack_file).collect();
        let digest_packs: BTreeSet<&str> = PACK_SHA256.iter().map(|&(name, _)| name).collect();
        assert_eq!(
            digest_packs.len(),
            PACK_SHA256.len(),
            "duplicate PACK_SHA256 entry"
        );
        assert_eq!(manifest_packs, digest_packs);
        for &(name, hash) in PACK_SHA256 {
            assert!(
                is_lower_hex_sha256(hash),
                "invalid sha256 for {name}: {hash}"
            );
        }
    }

    #[test]
    fn sha256_hasher_matches_standard_vectors() {
        let empty = Sha256Hasher::new().finish_hex();
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut abc = Sha256Hasher::new();
        abc.update(b"abc");
        assert_eq!(
            abc.finish_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut multi = Sha256Hasher::new();
        multi.update(b"The quick brown fox jumps over ");
        multi.update(b"the lazy dog");
        multi.update(b" and keeps running past sixty-four bytes!");
        let mut single = Sha256Hasher::new();
        single.update(
            b"The quick brown fox jumps over the lazy dog and keeps running past sixty-four bytes!",
        );
        assert_eq!(multi.finish_hex(), single.finish_hex());

        assert!(verify_sha256(&empty, &empty, "empty.gz").is_ok());
        let err = verify_sha256("deadbeef", &empty, "test.tzf.gz").unwrap_err();
        assert!(err.contains("checksum mismatch"));
        assert!(err.contains("test.tzf.gz"));
        assert!(err.contains("deadbeef"));
        assert!(err.contains(&empty));
    }

    #[test]
    fn checksum_mismatch_leaves_existing_installed_pack_untouched() {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let tmp = std::env::temp_dir().join(format!("hush-sha-mismatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let local_file = "sample.tzf";
        let remote_file = "sample.tzf.gz";
        let final_path = tmp.join(local_file);
        let gz_path = tmp.join(remote_file);
        let tmp_path = tmp.join(format!("{local_file}.tmp"));
        let sentinel = b"existing-installed-pack";
        fs::write(&final_path, sentinel).unwrap();

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"replacement-pack-payload").unwrap();
        let gz_bytes = encoder.finish().unwrap();

        let mut cursor = std::io::Cursor::new(&gz_bytes);
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";
        let err = download_and_verify_from_reader(
            &mut cursor,
            &tmp,
            &PackTransfer {
                remote_file,
                local_file,
                expected_bytes: gz_bytes.len() as u64,
                content_len: gz_bytes.len() as u64,
                expected_sha256: wrong_hash,
                overall_done: 0,
                overall_total: gz_bytes.len() as u64,
            },
            &mut |_| {},
        )
        .unwrap_err();

        assert!(err.contains("checksum mismatch"));
        assert!(err.contains(remote_file));
        assert_eq!(fs::read(&final_path).unwrap(), sentinel);
        assert!(!gz_path.exists());
        assert!(!tmp_path.exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}

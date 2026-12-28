use std::time::Duration;

pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/saikumargudelly/hush/releases/latest";
pub const RELEASE_URL_PREFIX: &str = "https://github.com/saikumargudelly/hush/releases/tag/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub url: String,
}

/// Parse a `v`-optional `major.minor.patch` semver string.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim();
    let core = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` when `candidate` is strictly newer than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    cand > cur
}

/// Parse top-level `"tag_name"` and `"html_url"` from a GitHub `/releases/latest` JSON body.
/// Nested objects/arrays (e.g. `author.html_url`, `assets[].uploader.html_url`) are skipped.
pub fn parse_latest_release_json(body: &str) -> Option<ReleaseInfo> {
    let mut bytes = body.as_bytes();
    skip_ws(&mut bytes);
    if !consume_byte(&mut bytes, b'{') {
        return None;
    }

    let mut tag_name: Option<String> = None;
    let mut html_url: Option<String> = None;

    loop {
        skip_ws(&mut bytes);
        if consume_byte(&mut bytes, b'}') {
            break;
        }
        let key = parse_json_string(&mut bytes)?;
        skip_ws(&mut bytes);
        if !consume_byte(&mut bytes, b':') {
            return None;
        }
        skip_ws(&mut bytes);

        match key.as_str() {
            "tag_name" => {
                tag_name = Some(parse_json_string(&mut bytes)?);
            }
            "html_url" => {
                html_url = Some(parse_json_string(&mut bytes)?);
            }
            _ => {
                skip_json_value(&mut bytes)?;
            }
        }

        skip_ws(&mut bytes);
        if consume_byte(&mut bytes, b',') {
            continue;
        }
        if consume_byte(&mut bytes, b'}') {
            break;
        }
        return None;
    }

    let tag = tag_name?;
    let url = html_url?;
    if !url.starts_with(RELEASE_URL_PREFIX) || url.len() <= RELEASE_URL_PREFIX.len() {
        return None;
    }
    let (major, minor, patch) = parse_semver(&tag)?;
    Some(ReleaseInfo {
        version: format!("{major}.{minor}.{patch}"),
        tag,
        url,
    })
}

/// Query GitHub for the latest Hush release.
/// Returns `Ok(None)` when already up to date or when the API responds with HTTP 404.
pub fn check_latest_release(current_version: &str) -> Result<Option<ReleaseInfo>, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_recv_body(Some(Duration::from_secs(10)))
        .build()
        .new_agent();

    let user_agent = format!("Hush/{current_version}");
    let resp = match agent
        .get(LATEST_RELEASE_API_URL)
        .header("User-Agent", &user_agent)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(err) => return Err(format!("update check failed: {err}")),
    };

    let body = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("failed to read release response: {e}"))?;

    let Some(info) = parse_latest_release_json(&body) else {
        return Err("invalid release response from GitHub".into());
    };

    if is_newer_version(current_version, &info.version) {
        Ok(Some(info))
    } else {
        Ok(None)
    }
}

fn skip_ws(bytes: &mut &[u8]) {
    while let Some(&b) = bytes.first() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            *bytes = &bytes[1..];
        } else {
            break;
        }
    }
}

fn consume_byte(bytes: &mut &[u8], expected: u8) -> bool {
    if bytes.first() == Some(&expected) {
        *bytes = &bytes[1..];
        true
    } else {
        false
    }
}

fn parse_json_string(bytes: &mut &[u8]) -> Option<String> {
    if !consume_byte(bytes, b'"') {
        return None;
    }
    let mut out = String::new();
    while let Some(&b) = bytes.first() {
        *bytes = &bytes[1..];
        match b {
            b'"' => return Some(out),
            b'\\' => {
                let esc = *bytes.first()?;
                *bytes = &bytes[1..];
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if bytes.len() < 4 {
                            return None;
                        }
                        let hex = std::str::from_utf8(&bytes[..4]).ok()?;
                        let code = u16::from_str_radix(hex, 16).ok()?;
                        *bytes = &bytes[4..];
                        if (0xD800..=0xDBFF).contains(&code) {
                            if bytes.len() < 6 || &bytes[..2] != br"\u" {
                                return None;
                            }
                            let low_hex = std::str::from_utf8(&bytes[2..6]).ok()?;
                            let low = u16::from_str_radix(low_hex, 16).ok()?;
                            *bytes = &bytes[6..];
                            let combined =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(combined)?);
                        } else {
                            out.push(char::from_u32(code as u32)?);
                        }
                    }
                    _ => return None,
                }
            }
            _ => {
                // Multi-byte UTF-8: re-prepend and consume the full scalar value.
                let rest = std::slice::from_ref(&b);
                if b < 0x80 {
                    out.push(b as char);
                } else {
                    let len = if b & 0xE0 == 0xC0 {
                        2
                    } else if b & 0xF0 == 0xE0 {
                        3
                    } else if b & 0xF8 == 0xF0 {
                        4
                    } else {
                        return None;
                    };
                    if bytes.len() + 1 < len {
                        return None;
                    }
                    let mut buf = [0u8; 4];
                    buf[0] = rest[0];
                    buf[1..len].copy_from_slice(&bytes[..len - 1]);
                    *bytes = &bytes[len - 1..];
                    out.push_str(std::str::from_utf8(&buf[..len]).ok()?);
                }
            }
        }
    }
    None
}

fn skip_json_value(bytes: &mut &[u8]) -> Option<()> {
    skip_ws(bytes);
    match *bytes.first()? {
        b'"' => {
            let _ = parse_json_string(bytes)?;
            Some(())
        }
        b'{' => skip_json_container(bytes, b'{', b'}'),
        b'[' => skip_json_container(bytes, b'[', b']'),
        b't' => strip_literal(bytes, b"true"),
        b'f' => strip_literal(bytes, b"false"),
        b'n' => strip_literal(bytes, b"null"),
        b'-' | b'0'..=b'9' => {
            while let Some(&b) = bytes.first() {
                if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                    *bytes = &bytes[1..];
                } else {
                    break;
                }
            }
            Some(())
        }
        _ => None,
    }
}

fn strip_literal(bytes: &mut &[u8], lit: &[u8]) -> Option<()> {
    if bytes.starts_with(lit) {
        *bytes = &bytes[lit.len()..];
        Some(())
    } else {
        None
    }
}

fn skip_json_container(bytes: &mut &[u8], open: u8, close: u8) -> Option<()> {
    if !consume_byte(bytes, open) {
        return None;
    }
    let mut depth = 1usize;
    while depth > 0 {
        let b = *bytes.first()?;
        if b == b'"' {
            let _ = parse_json_string(bytes)?;
            continue;
        }
        *bytes = &bytes[1..];
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.1.1"), Some((0, 1, 1)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver(" 1.0.10 "), Some((1, 0, 10)));
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);
        assert_eq!(parse_semver("v1.2.3-beta.1"), None);

        assert!(is_newer_version("0.1.1", "0.1.2"));
        assert!(is_newer_version("0.1.1", "v0.2.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.1.1", "0.1.1"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.1", "invalid"));
    }

    #[test]
    fn parses_full_github_release_fixture_ignoring_nested_html_urls() {
        let fixture = r#"{
            "url": "https://api.github.com/repos/saikumargudelly/hush/releases/123456",
            "assets_url": "https://api.github.com/repos/saikumargudelly/hush/releases/123456/assets",
            "id": 123456,
            "author": {
                "login": "saikumargudelly",
                "id": 42,
                "html_url": "https://github.com/saikumargudelly",
                "tag_name": "v9.9.9"
            },
            "assets": [
                {
                    "id": 999,
                    "name": "Hush-macos-aarch64.dmg",
                    "browser_download_url": "https://github.com/saikumargudelly/hush/releases/download/v0.2.0/Hush-macos-aarch64.dmg",
                    "uploader": {
                        "login": "github-actions[bot]",
                        "html_url": "https://github.com/apps/github-actions"
                    }
                }
            ],
            "tag_name": "v0.2.0",
            "name": "Hush v0.2.0",
            "draft": false,
            "prerelease": false,
            "body": "Release notes with escaped \"quotes\" and {braces} and \"html_url\": \"https://evil.example\".",
            "html_url": "https://github.com/saikumargudelly/hush/releases/tag/v0.2.0"
        }"#;

        let info = parse_latest_release_json(fixture).expect("fixture should parse");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag, "v0.2.0");
        assert_eq!(
            info.url,
            "https://github.com/saikumargudelly/hush/releases/tag/v0.2.0"
        );
    }

    #[test]
    fn rejects_disallowed_release_urls() {
        let cases = [
            "https://github.com/saikumargudelly/hush/releases",
            "https://github.com/saikumargudelly/hush/releases/tag/",
            "http://github.com/saikumargudelly/hush/releases/tag/v0.2.0",
            "https://evil.example/saikumargudelly/hush/releases/tag/v0.2.0",
            "https://github.com/other/hush/releases/tag/v0.2.0",
        ];
        for bad_url in cases {
            let body = format!(r#"{{"tag_name":"v0.2.0","html_url":"{bad_url}"}}"#);
            assert_eq!(parse_latest_release_json(&body), None, "url={bad_url}");
        }
    }

    #[test]
    fn rejects_malformed_or_incomplete_json() {
        assert_eq!(parse_latest_release_json(""), None);
        assert_eq!(parse_latest_release_json("[]"), None);
        assert_eq!(parse_latest_release_json(r#"{"tag_name":"v0.2.0"}"#), None);
        assert_eq!(
            parse_latest_release_json(
                r#"{"html_url":"https://github.com/saikumargudelly/hush/releases/tag/v0.2.0"}"#
            ),
            None
        );
        assert_eq!(
            parse_latest_release_json(r#"{"tag_name":"v0.2.0","html_url":"https://github.com/"#),
            None
        );
    }
}

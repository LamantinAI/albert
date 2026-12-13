//! Sanitize and bound raw LLM provider error text for operator diagnostics.
//! User-facing messages never use this output; logs still scrub credentials.

const SCAN_LIMIT_CHARS: usize = 4096;
const REDACTED: &str = "<redacted>";

const SENSITIVE_KEYS: &[&str] = &[
    "x-api-key",
    "api_key",
    "api-key",
    "apikey",
    "access_token",
    "refresh_token",
    "authorization",
    "chatgpt-account-id",
    "client_secret",
    "secret",
    "password",
    "token",
];

const TOKEN_PREFIXES: &[&str] = &["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-"];

/// Return a single-line, credential-scrubbed excerpt of a raw provider error,
/// bounded to `max_chars` Unicode scalar values.
pub(crate) fn sanitize_provider_error(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let exceeded_scan = raw.chars().nth(SCAN_LIMIT_CHARS).is_some();
    let collapsed = collapse_whitespace(raw, SCAN_LIMIT_CHARS);
    let scrubbed = redact_url_userinfo(&collapsed);
    let scrubbed = redact_auth_schemes(&scrubbed);
    let scrubbed = redact_key_values(&scrubbed);
    let scrubbed = redact_standalone_tokens(&scrubbed);
    truncate_chars(&scrubbed, max_chars, exceeded_scan)
}

fn collapse_whitespace(input: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in input.chars().take(limit) {
        if ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        out.push_str(&rest[..idx + 3]);
        rest = &rest[idx + 3..];
        let auth_end = rest
            .find(|ch: char| {
                ch.is_whitespace()
                    || matches!(ch, '/' | '?' | '#' | '"' | '\'' | ')' | '}' | ',' | ';')
            })
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push_str(&authority[at..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[auth_end..];
    }
    out.push_str(rest);
    out
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary {
            let tail = &input[i..];
            let scheme = ["bearer ", "basic "]
                .into_iter()
                .find(|prefix| starts_with_ascii_ignore_case(tail, prefix));
            if let Some(prefix) = scheme {
                out.push_str(&tail[..prefix.len()]);
                i += prefix.len();
                while i < bytes.len() && bytes[i] == b' ' {
                    out.push(' ');
                    i += 1;
                }
                let end = scan_unquoted_value(input, i);
                if end > i {
                    out.push_str(REDACTED);
                    i = end;
                }
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_key_values(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
        if boundary {
            let tail = &input[i..];
            let matched = SENSITIVE_KEYS
                .iter()
                .copied()
                .find(|key| starts_with_ascii_ignore_case(tail, key));
            if let Some(key) = matched {
                let mut cursor = i + key.len();
                // Optional closing quote right after key name (e.g. JSON `"api_key":`).
                if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
                    cursor += 1;
                }
                while cursor < bytes.len() && bytes[cursor] == b' ' {
                    cursor += 1;
                }
                if cursor < bytes.len() && matches!(bytes[cursor], b':' | b'=') {
                    cursor += 1;
                    while cursor < bytes.len() && bytes[cursor] == b' ' {
                        cursor += 1;
                    }
                    // Preserve already-scrubbed `Bearer <redacted>` / `Basic <redacted>`.
                    if is_scrubbed_auth_scheme(&input[cursor..]) {
                        out.push_str(&input[i..cursor]);
                        i = cursor;
                        continue;
                    }
                    if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
                        let quote = bytes[cursor];
                        out.push_str(&input[i..=cursor]);
                        cursor += 1;
                        let end = scan_quoted_value(bytes, cursor, quote);
                        out.push_str(REDACTED);
                        if end < bytes.len() {
                            out.push(quote as char);
                            i = end + 1;
                        } else {
                            i = end;
                        }
                        continue;
                    }
                    let end = scan_unquoted_value(input, cursor);
                    if end > cursor {
                        out.push_str(&input[i..cursor]);
                        out.push_str(REDACTED);
                        i = end;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_standalone_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if is_token_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_token_byte(bytes[i]) {
                i += 1;
            }
            let raw_token = &input[start..i];
            let trimmed = raw_token.trim_end_matches('.');
            let suffix = &raw_token[trimmed.len()..];
            if looks_like_secret_token(trimmed) {
                out.push_str(REDACTED);
                out.push_str(suffix);
            } else {
                out.push_str(raw_token);
            }
        } else {
            let ch = input[i..].chars().next().expect("valid char boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn starts_with_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_scrubbed_auth_scheme(value: &str) -> bool {
    ["bearer <redacted>", "basic <redacted>"]
        .into_iter()
        .any(|prefix| starts_with_ascii_ignore_case(value, prefix))
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn looks_like_secret_token(token: &str) -> bool {
    if TOKEN_PREFIXES.iter().any(|prefix| {
        token.len() >= prefix.len() + 8 && starts_with_ascii_ignore_case(token, prefix)
    }) {
        return true;
    }
    if token.len() >= 20 && token.starts_with("eyJ") {
        let mut parts = token.split('.');
        if let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            return !a.is_empty() && !b.is_empty() && !c.is_empty();
        }
    }
    false
}

fn scan_quoted_value(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
        } else if bytes[i] == b'\\' {
            escaped = true;
        } else if bytes[i] == quote {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_unquoted_value(input: &str, start: usize) -> usize {
    let tail = &input[start..];
    let rel = tail
        .find(|ch: char| {
            ch.is_whitespace() || matches!(ch, '&' | ',' | ';' | '}' | ']' | ')' | '"' | '\'' | '>')
        })
        .unwrap_or(tail.len());
    start + rel
}

fn truncate_chars(text: &str, max_chars: usize, force_ellipsis: bool) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    let truncated = force_ellipsis || chars.next().is_some();
    if truncated && max_chars > 3 {
        let mut clipped: String = prefix.chars().take(max_chars - 3).collect();
        clipped.push_str("...");
        clipped
    } else {
        prefix
    }
}

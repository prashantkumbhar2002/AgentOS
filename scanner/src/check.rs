//! Checks that confirm a regex match, and the small pure functions they use.
//!
//! A regex finds a candidate by its shape. A check then reads the candidate,
//! and sometimes the text around it, and decides whether it is a finding.

use std::collections::HashMap;
use std::ops::Range;

use serde_json::Value;

/// A check sees the whole text, the range of the full regex match, and the
/// range of the secret part. It returns `false` to drop the candidate.
pub(crate) type Check = fn(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;

/// The Luhn checksum that payment card numbers carry. The input holds ASCII digits only.
pub(crate) fn luhn(digits: &str) -> bool {
    let mut sum = 0;
    // Counted from the right, every second digit is doubled.
    for (position, byte) in digits.bytes().rev().enumerate() {
        let mut digit = u32::from(byte - b'0');
        if position % 2 == 1 {
            digit *= 2;
            if digit > 9 {
                digit -= 9;
            }
        }
        sum += digit;
    }
    sum.is_multiple_of(10)
}

/// Shannon entropy in bits per character. Random text scores high, words and hex score lower.
pub(crate) fn entropy(text: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    for character in text.chars() {
        *counts.entry(character).or_default() += 1;
    }
    let total = text.chars().count() as f64;
    counts
        .values()
        .map(|&count| {
            let share = count as f64 / total;
            -share * share.log2()
        })
        .sum()
}

/// Decodes base64url text (RFC 4648, section 5). Padding is optional.
pub(crate) fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    // Four characters hold three bytes. One left-over character holds less than a byte.
    if text.len() % 4 == 1 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for character in text.bytes() {
        let value = match character {
            b'A'..=b'Z' => character - b'A',
            b'a'..=b'z' => character - b'a' + 26,
            b'0'..=b'9' => character - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    Some(bytes)
}

/// Words that stand where a secret goes, in any letter case.
const PLACEHOLDER_WORDS: [&str; 9] = [
    "changeme",
    "placeholder",
    "example",
    "none",
    "null",
    "nil",
    "undefined",
    "true",
    "false",
];

/// Whether a value only stands in for a secret: empty, a variable reference,
/// a template, a function call, a filler, or an existing marker.
pub(crate) fn is_placeholder(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return true;
    };
    is_variable_reference(value)
        || value.starts_with("{{")
        || value.starts_with("[REDACTED:")
        || (value.starts_with('<') && value.ends_with('>'))
        || is_call(value)
        || value.chars().all(|character| character == first)
        || PLACEHOLDER_WORDS
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word))
}

/// `$NAME`, `${...}`, or `$(...)`. A password may start with `$` too, so the
/// whole value must have one of these shapes.
fn is_variable_reference(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('$') else {
        return false;
    };
    if let Some(inner) = rest.strip_prefix('{') {
        return inner.len() > 1 && inner.find('}') == Some(inner.len() - 1);
    }
    if rest.starts_with('(') {
        return rest.len() > 2 && rest.ends_with(')');
    }
    let mut characters = rest.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// A call like `get_token()` or `os.environ.get(KEY)`: a name, then brackets
/// up to the end. It is code, not a value. A password may hold a bracket too.
fn is_call(value: &str) -> bool {
    let Some(open) = value.find('(') else {
        return false;
    };
    let name = &value[..open];
    value.ends_with(')')
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | ':')
        })
}

/// Whether a match is glued to a word on its left: an ASCII letter or digit
/// stands directly before it. The letter of an escaped line break or tab
/// (`\n` in serialized JSON) does not count.
fn glued_to_a_word(text: &str, start: usize) -> bool {
    let before = &text[..start];
    let mut characters = before.chars().rev();
    match characters.next() {
        Some('n' | 'r' | 't') => characters.next() != Some('\\'),
        Some(character) => character.is_ascii_alphanumeric(),
        None => false,
    }
}

/// How far back `email_context` reads. A fixed limit keeps the check linear
/// on a long text with no spaces. No URL user part is this long.
const LOOK_BACK: usize = 256;

/// 13 to 19 digits, a first digit that a card network uses, and a valid Luhn checksum.
pub(crate) fn payment_card(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    let digits: String = text[secret].chars().filter(char::is_ascii_digit).collect();
    // Visa starts with 4, Mastercard with 5 or 2, Amex and JCB with 3, Discover and UnionPay with 6.
    let issuer_digit = matches!(digits.as_bytes().first(), Some(b'2'..=b'6'));
    (13..=19).contains(&digits.len()) && issuer_digit && luhn(&digits)
}

/// The first part of a JWT decodes to a JSON object with a string `alg`.
pub(crate) fn jwt_header(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    let header = text[secret].split('.').next().unwrap_or_default();
    let Some(bytes) = decode_base64url(header) else {
        return false;
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(members)) => members.get("alg").is_some_and(Value::is_string),
        _ => false,
    }
}

/// Below this many bits per character, a long string is taken for a word, a path, or hex.
const ENTROPY_THRESHOLD: f64 = 4.5;

pub(crate) fn high_entropy(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    entropy(&text[secret]) >= ENTROPY_THRESHOLD
}

pub(crate) fn not_placeholder(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    !is_placeholder(&text[secret])
}

/// Drops two shapes that look like an email address and are not one:
/// `password@host` inside a URL, and a remote like `git@host:path`.
pub(crate) fn email_context(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    // The stretch from the previous whitespace or quote up to the match.
    let mut window_start = secret.start.saturating_sub(LOOK_BACK);
    while !text.is_char_boundary(window_start) {
        window_start += 1;
    }
    let before = &text[window_start..secret.start];
    let stretch_start = before
        .rfind(|character: char| character.is_whitespace() || character == '"' || character == '\'')
        .map_or(0, |at| at + 1);
    let stretch = &before[stretch_start..];
    if let Some(at) = stretch.find("://") {
        // No `/`, `?`, or `#` after the scheme means the match is still in the host part.
        let in_authority = !stretch[at + 3..].contains(['/', '?', '#']);
        if in_authority {
            return false;
        }
    }

    let mut after = text[secret.end..].chars();
    let remote_path = after.next() == Some(':')
        && after.next().is_some_and(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '/' | '~' | '.')
        });
    !remote_path
}

/// 8 to 15 digits, and no ASCII letter or digit directly before the `+`.
pub(crate) fn phone_shape(text: &str, _whole: Range<usize>, secret: Range<usize>) -> bool {
    let digits = text[secret.clone()]
        .chars()
        .filter(char::is_ascii_digit)
        .count();
    (8..=15).contains(&digits) && !glued_to_a_word(text, secret.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The range of `part` in `text`. The checks get it twice, as the whole match and as the secret part.
    fn range_of(text: &str, part: &str) -> Range<usize> {
        let start = text.find(part).expect("the part is in the text");
        start..start + part.len()
    }

    fn run(check: Check, text: &str, part: &str) -> bool {
        check(text, range_of(text, part), range_of(text, part))
    }

    #[test]
    fn luhn_accepts_valid_numbers() {
        assert!(luhn("4111111111111111"));
        assert!(luhn("378282246310005"));
    }

    #[test]
    fn luhn_rejects_a_changed_digit() {
        assert!(!luhn("4111111111111112"));
    }

    #[test]
    fn entropy_of_one_repeated_character_is_zero() {
        assert_eq!(entropy("aaaa"), 0.0);
    }

    #[test]
    fn entropy_of_four_distinct_characters_is_two() {
        assert_eq!(entropy("abcd"), 2.0);
    }

    #[test]
    fn entropy_of_nothing_is_zero() {
        assert_eq!(entropy(""), 0.0);
    }

    #[test]
    fn entropy_splits_random_from_hex_and_paths() {
        assert!(entropy("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY") >= 4.5);
        assert!(entropy("da39a3ee5e6b4b0d3255bfef95601890afd80709") < 4.5);
        assert!(entropy("src/components/agents/RotateApiKeyDialog") < 4.5);
    }

    #[test]
    fn decodes_base64url() {
        assert_eq!(
            decode_base64url("eyJhbGciOiJIUzI1NiJ9").unwrap(),
            br#"{"alg":"HS256"}"#
        );
        assert_eq!(decode_base64url("-_8").unwrap(), [0xfb, 0xff]);
        assert_eq!(decode_base64url("-_8=").unwrap(), [0xfb, 0xff]);
        assert_eq!(decode_base64url("").unwrap(), [0u8; 0]);
        assert!(decode_base64url("a b").is_none());
        // One character alone cannot hold a byte.
        assert!(decode_base64url("a").is_none());
    }

    #[test]
    fn placeholders() {
        for value in [
            "",
            "${DB_PASSWORD}",
            "$TOKEN",
            "{{ secret }}",
            "<your-key>",
            "get_token()",
            "os.environ.get(KEY)",
            "vault::read(path)",
            "${DB_PASSWORD:-none}",
            "$(cat_secret_file)",
            "xxxx",
            "****",
            "ChangeMe",
            "NULL",
            "[REDACTED:email]",
        ] {
            assert!(is_placeholder(value), "{value}");
        }
        for value in [
            "hunter2",
            "abc123def",
            "x1x2",
            "<not closed",
            "a>",
            // Real passwords that only look a little like code.
            "pa(ss",
            "Tr0ub(dor&3",
            "f(x)y",
            "$ecret!99",
            "$2b$12$abcdefghijklmnopqrstuv",
            "${open",
        ] {
            assert!(!is_placeholder(value), "{value}");
        }
    }

    #[test]
    fn card_needs_issuer_digit_and_luhn() {
        assert!(run(
            payment_card,
            "card 4111 1111 1111 1111 ok",
            "4111 1111 1111 1111"
        ));
        assert!(run(
            payment_card,
            "4111-1111-1111-1111",
            "4111-1111-1111-1111"
        ));
        // A millisecond timestamp starts with 1.
        assert!(!run(payment_card, "1703318400000", "1703318400000"));
        assert!(!run(
            payment_card,
            "4111 1111 1111 1112",
            "4111 1111 1111 1112"
        ));
        // Twelve digits are too few.
        assert!(!run(payment_card, "411111111111", "411111111111"));
    }

    #[test]
    fn jwt_header_needs_alg() {
        let signed = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";
        assert!(run(jwt_header, signed, signed));
        // The first part decodes to {"foo":"bar"}.
        let no_alg = "eyJmb28iOiJiYXIifQ.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";
        assert!(!run(jwt_header, no_alg, no_alg));
        assert!(!run(jwt_header, "not base64!.x.y", "not base64!.x.y"));
    }

    #[test]
    fn high_entropy_uses_the_threshold() {
        let random = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        assert!(run(high_entropy, random, random));
        let hex = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
        assert!(!run(high_entropy, hex, hex));
    }

    #[test]
    fn not_placeholder_reads_the_secret_part() {
        let text = "password = ${DB_PASSWORD}";
        assert!(!not_placeholder(
            text,
            0..text.len(),
            range_of(text, "${DB_PASSWORD}")
        ));
        let text = "password = hunter2";
        assert!(not_placeholder(
            text,
            0..text.len(),
            range_of(text, "hunter2")
        ));
    }

    #[test]
    fn email_context_rejects_url_userinfo_and_git_remotes() {
        assert!(!run(
            email_context,
            "postgres://app:hunter2@db.example.com/x",
            "hunter2@db.example.com"
        ));
        assert!(!run(
            email_context,
            "git@github.com:org/repo.git",
            "git@github.com"
        ));
        assert!(run(
            email_context,
            "https://example.com/?to=jane@example.com",
            "jane@example.com"
        ));
        assert!(run(
            email_context,
            "mailto:jane@example.com",
            "jane@example.com"
        ));
        assert!(run(
            email_context,
            "mail jane@example.com now",
            "jane@example.com"
        ));
        // A colon that ends a clause is not a remote path.
        assert!(run(
            email_context,
            "to jane@example.com: hello",
            "jane@example.com"
        ));
        // The look back stops at a quote.
        assert!(run(
            email_context,
            r#"{"url":"https://example.com","to":"jane@example.com"}"#,
            "jane@example.com"
        ));
    }

    #[test]
    fn phone_shape_counts_digits_and_checks_the_left_side() {
        assert!(run(
            phone_shape,
            "call +1 (415) 555-0132 now",
            "+1 (415) 555-0132"
        ));
        assert!(run(phone_shape, "+919876543210", "+919876543210"));
        assert!(!run(phone_shape, "x+12345678901", "+12345678901"));
        assert!(!run(phone_shape, "+1 23", "+1 23"));
        // Sixteen digits are too many.
        assert!(!run(phone_shape, "+1234567890123456", "+1234567890123456"));
    }
}

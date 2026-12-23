//! Properties that hold for the whole rule set, checked on one text that
//! holds a value for every built-in rule.

use std::collections::BTreeSet;

use scanner::{Group, ScanConfig, Scanner, rule_ids};

const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";
const KEY_BODY: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";

/// The values planted in the corpus. Each is put together at run time, so the
/// source holds no complete token. None of them may survive redaction.
fn planted() -> Vec<String> {
    let openai_mark = ["T3Blbk", "FJ"].concat();
    vec![
        "AKIAIOSFODNN7EXAMPLE".to_string(),
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        format!("ghp_{}", "A".repeat(36)),
        format!("github_pat_{}", "a1_".repeat(28)),
        format!("xoxb-{}-{}", "1234567890", "a".repeat(24)),
        format!("sk_{}_{}", "live", "a1B2".repeat(6)),
        format!("AIza{}abc", "a-_1".repeat(8)),
        format!("sk-ant-{}-{}", "api03", "c".repeat(40)),
        format!("sk-{}{openai_mark}{}", "d".repeat(20), "e".repeat(20)),
        KEY_BODY.to_string(),
        JWT.to_string(),
        "s3cr3tPw".to_string(),
        "abcdefgh12345678".to_string(),
        "hunter2-value".to_string(),
        "Zx8Qp2Lm9Vr4Tn7Kc1Hs6Wd3Jf0Bg5Ya".to_string(),
        "jane.doe@example.com".to_string(),
        "+1 (415) 555-0132".to_string(),
        "4111 1111 1111 1111".to_string(),
    ]
}

/// Prose, a `.env` block, a JSON snippet, and one planted value per rule,
/// with words that are not ASCII between them.
fn corpus() -> String {
    let v = planted();
    format!(
        "Notes für das Team, 日本語 too.\n\
         é key id {} ü\n\
         aws_secret_access_key = {}\n\
         日本 push with {} now\n\
         ñ fine grained {} ß\n\
         slack {} ö\n\
         stripe {} å\n\
         maps {} ç\n\
         claude {} ø\n\
         gpt {} æ\n\
         -----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n\
         session {} é\n\
         db postgres://app:{}@db.example.com/x ü\n\
         Authorization: Bearer {}\n\
         # .env\nDB_PASSWORD={}\nPORT=8080\n\
         blob {} ñ\n\
         {{\"contact\": \"{}\", \"phone\": \"{}\"}}\n\
         card {} — danke.\n",
        v[0],
        v[1],
        v[2],
        v[3],
        v[4],
        v[5],
        v[6],
        v[7],
        v[8],
        v[9],
        v[10],
        v[11],
        v[12],
        v[13],
        v[14],
        v[15],
        v[16],
        v[17],
    )
}

fn all() -> Scanner {
    Scanner::new(&ScanConfig::default(), &Group::ALL).unwrap()
}

#[test]
fn every_builtin_rule_fires_on_the_corpus() {
    let found: BTreeSet<String> = all()
        .scan(&corpus())
        .into_iter()
        .map(|finding| finding.rule)
        .collect();
    // The corpus is plain text, so the JSON key rule has nothing to judge.
    let expected: BTreeSet<String> = rule_ids()
        .into_iter()
        .filter(|id| *id != "generic_key_name")
        .map(str::to_string)
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn rule_ids_lists_every_rule_once() {
    let ids = rule_ids();
    assert_eq!(ids.len(), 19);
    assert_eq!(ids.first(), Some(&"aws_access_key_id"));
    assert_eq!(ids.last(), Some(&"generic_key_name"));
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len());
}

#[test]
fn redaction_is_idempotent() {
    let scanner = all();
    let once = scanner.redact(&corpus()).text.into_owned();
    let twice = scanner.redact(&once).text.into_owned();
    assert_eq!(twice, once);
}

#[test]
fn redacted_text_has_no_findings() {
    let scanner = all();
    let redacted = scanner.redact(&corpus()).text.into_owned();
    assert_eq!(scanner.scan(&redacted), []);
}

#[test]
fn findings_are_ordered_and_apart() {
    let corpus = corpus();
    let findings = all().scan(&corpus);
    assert!(!findings.is_empty());
    let mut previous_end = 0;
    for finding in &findings {
        assert!(finding.start >= previous_end, "{finding:?}");
        assert!(finding.start < finding.end, "{finding:?}");
        assert!(corpus.is_char_boundary(finding.start), "{finding:?}");
        assert!(corpus.is_char_boundary(finding.end), "{finding:?}");
        previous_end = finding.end;
    }
}

#[test]
fn no_planted_value_survives() {
    let redacted = all().redact(&corpus()).text.into_owned();
    for value in planted() {
        assert!(!redacted.contains(&value), "survived: {}…", &value[..6]);
    }
    // What is not a finding stays as it was.
    for kept in [
        "Notes für das Team, 日本語 too.",
        "PORT=8080",
        "db.example.com/x",
        "— danke.",
    ] {
        assert!(redacted.contains(kept), "lost: {kept}");
    }
}

#[test]
fn findings_hold_no_value() {
    let findings = format!("{:?}", all().scan(&corpus()));
    for value in planted() {
        assert!(!findings.contains(&value), "leaked: {}…", &value[..6]);
    }
}

#[test]
fn the_secret_group_alone_leaves_personal_data() {
    let scanner = Scanner::new(&ScanConfig::default(), &[Group::Secret]).unwrap();
    let redacted = scanner.redact(&corpus()).text.into_owned();
    for kept in [
        "jane.doe@example.com",
        "+1 (415) 555-0132",
        "4111 1111 1111 1111",
        "hunter2-value",
    ] {
        assert!(redacted.contains(kept), "lost: {kept}");
    }
    assert!(!redacted.contains(&planted()[2]));
}

// ---- The same values in harder surroundings ----

/// One line per built-in rule, with the planted value of that line. The value
/// or its context starts the line, so in a joined text a line break comes
/// directly before it.
fn lines() -> Vec<(String, String)> {
    let v = planted();
    let line = |template: &str, value: &String| (template.replace("{}", value), value.clone());
    vec![
        line("{}", &v[0]),
        line("aws_secret_access_key = {}", &v[1]),
        line("{}", &v[2]),
        line("{}", &v[3]),
        line("{}", &v[4]),
        line("{}", &v[5]),
        line("{}", &v[6]),
        line("{}", &v[7]),
        line("{}", &v[8]),
        line(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            &v[9],
        ),
        line("{}", &v[10]),
        line("postgres://app:{}@db.example.com/x", &v[11]),
        line("Authorization: Bearer {}", &v[12]),
        line("DB_PASSWORD={}", &v[13]),
        line("{}", &v[14]),
        line("{}", &v[15]),
        line("{}", &v[16]),
        line("{}", &v[17]),
    ]
}

fn fired(scanner: &Scanner, text: &str) -> BTreeSet<String> {
    scanner
        .scan(text)
        .into_iter()
        .map(|finding| finding.rule)
        .collect()
}

fn text_rules() -> BTreeSet<String> {
    rule_ids()
        .into_iter()
        .filter(|id| *id != "generic_key_name")
        .map(str::to_string)
        .collect()
}

#[test]
fn every_rule_fires_at_the_start_of_a_line() {
    let text: Vec<String> = lines().into_iter().map(|(line, _)| line).collect();
    assert_eq!(fired(&all(), &text.join("\n")), text_rules());
}

#[test]
fn every_rule_fires_in_serialized_json() {
    // A tool result often holds a document as text. Its line breaks and quotes are escaped.
    let text: Vec<String> = lines().into_iter().map(|(line, _)| line).collect();
    let document = serde_json::json!({"stdout": text.join("\n"), "lines": text});
    let serialized = document.to_string();
    let scanner = all();
    assert_eq!(fired(&scanner, &serialized), text_rules());

    let redacted = scanner.redact(&serialized).text.into_owned();
    for value in planted() {
        assert!(!redacted.contains(&value), "survived: {}…", &value[..6]);
    }
    // Redaction left every escape whole, so the text is still a JSON document of the same shape.
    let parsed: serde_json::Value = serde_json::from_str(&redacted).expect("still valid JSON");
    assert_eq!(parsed["lines"].as_array().unwrap().len(), text.len());
}

#[test]
fn every_rule_fires_next_to_letters_that_are_not_ascii() {
    let scanner = all();
    for (line, value) in lines() {
        for (before, after) in [("トークンは", "です"), ("clé", "é")] {
            let text = format!("{before}{line}{after}");
            let redacted = scanner.redact(&text).text.into_owned();
            assert!(
                !redacted.contains(&value),
                "survived in {before}…{after}: {}…",
                &value[..6]
            );
            assert!(redacted.starts_with(before), "{redacted}");
        }
    }
}

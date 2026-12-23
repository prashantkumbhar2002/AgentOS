//! The scan engine: compiled rules, `scan`, and `redact`.

use std::borrow::Cow;
use std::collections::HashSet;

use regex::{Regex, RegexSet};

use crate::builtin::{BUILTIN, SECRET_NAME};
use crate::check::Check;
use crate::{CustomRule, Error, Finding, Group, ScanConfig, marker};

/// Matches a marker that an earlier pass left in the text.
const MARKER_PATTERN: &str = r"\[REDACTED:[a-z][a-z0-9_]*\]";

/// The id of the rule that judges a JSON value by the name of its key.
/// It has no pattern of its own, so it lives outside the rule table.
pub(crate) const KEY_NAME_RULE: &str = "generic_key_name";

/// The name of the capture group that limits the redacted part of a match.
const SECRET_GROUP: &str = "secret";

struct Rule {
    id: String,
    group: Group,
    regex: Regex,
    check: Option<Check>,
}

/// A match that passed every filter, before overlaps are merged.
struct Candidate {
    start: usize,
    end: usize,
    /// Index into `Scanner::rules`. A lower index is an earlier rule.
    rule: usize,
}

/// Compiled rules for one set of groups. Build it once and share it.
pub struct Scanner {
    rules: Vec<Rule>,
    /// Pattern 0 is the marker. Pattern `i + 1` belongs to `rules[i]`.
    /// One pass over a text tells which rules can match it at all.
    set: RegexSet,
    marker: Regex,
    allow: HashSet<String>,
    groups: Vec<Group>,
    /// Matches a JSON key that names a secret, like `db_password` or `Authorization`.
    key_name: Regex,
    /// `false` when the config disables the key-name rule.
    key_rule: bool,
}

/// Shows the rule ids only. The patterns are long and say nothing more.
impl std::fmt::Debug for Scanner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&str> = self.rules.iter().map(|rule| rule.id.as_str()).collect();
        formatter
            .debug_struct("Scanner")
            .field("rules", &ids)
            .finish()
    }
}

/// A text after redaction, with what was found in it.
#[derive(Debug)]
pub struct Redacted<'t> {
    /// Borrowed from the input when there was nothing to redact.
    pub text: Cow<'t, str>,
    pub findings: Vec<Finding>,
}

impl Scanner {
    /// Compiles the built-in rules and the custom rules of `config` that belong to `groups`.
    ///
    /// The whole config is checked, also the rules that `groups` leaves out,
    /// so an error does not depend on who reads the config.
    pub fn new(config: &ScanConfig, groups: &[Group]) -> Result<Scanner, Error> {
        let mut known: HashSet<&str> = BUILTIN.iter().map(|spec| spec.id).collect();
        known.insert(KEY_NAME_RULE);
        for custom in &config.rules {
            if !is_rule_id(&custom.id) {
                return Err(Error::InvalidRuleId {
                    rule: custom.id.clone(),
                });
            }
            if !known.insert(&custom.id) {
                return Err(Error::DuplicateRule {
                    rule: custom.id.clone(),
                });
            }
        }
        if let Some(unknown) = config
            .disable
            .iter()
            .find(|id| !known.contains(id.as_str()))
        {
            return Err(Error::UnknownRule {
                rule: unknown.clone(),
            });
        }

        let specs = BUILTIN
            .iter()
            .map(|spec| (spec.id, spec.group, spec.pattern, spec.check));
        let customs = config.rules.iter().map(custom_spec);
        let mut rules = Vec::new();
        for (id, group, pattern, check) in specs.chain(customs) {
            let regex = Regex::new(pattern).map_err(|source| Error::InvalidPattern {
                rule: id.to_string(),
                source,
            })?;
            let active = groups.contains(&group) && !config.disable.iter().any(|off| off == id);
            if active {
                rules.push(Rule {
                    id: id.to_string(),
                    group,
                    regex,
                    check,
                });
            }
        }

        let patterns =
            std::iter::once(MARKER_PATTERN).chain(rules.iter().map(|rule| rule.regex.as_str()));
        let set = RegexSet::new(patterns).expect("each pattern compiled alone above");
        Ok(Scanner {
            rules,
            set,
            marker: Regex::new(MARKER_PATTERN).expect("the marker pattern is valid"),
            allow: config.allow.iter().cloned().collect(),
            groups: groups.to_vec(),
            key_name: Regex::new(&format!("(?i)(?:{SECRET_NAME})$|^authorization$"))
                .expect("the key name pattern is valid"),
            key_rule: !config.disable.iter().any(|off| off == KEY_NAME_RULE),
        })
    }

    /// The findings in `text`, in text order. No two of them overlap.
    pub fn scan(&self, text: &str) -> Vec<Finding> {
        let hits = self.set.matches(text);
        if !hits.matched_any() {
            return Vec::new();
        }
        // Text inside a marker was redacted before. It is never a finding again.
        // The markers are in text order and do not overlap.
        let markers: Vec<(usize, usize)> = if hits.matched(0) {
            self.marker
                .find_iter(text)
                .map(|found| (found.start(), found.end()))
                .collect()
        } else {
            Vec::new()
        };

        let mut candidates = Vec::new();
        for (index, rule) in self.rules.iter().enumerate() {
            if !hits.matched(index + 1) {
                continue;
            }
            for captures in rule.regex.captures_iter(text) {
                let whole = captures.get(0).expect("group 0 is the whole match");
                let secret = captures.name(SECRET_GROUP).unwrap_or(whole);
                if secret.is_empty() || self.allow.contains(secret.as_str()) {
                    continue;
                }
                let Some((start, end)) = around_markers(&markers, secret.start(), secret.end())
                else {
                    continue;
                };
                if let Some(check) = rule.check
                    && !check(text, whole.range(), secret.range())
                {
                    continue;
                }
                candidates.push(Candidate {
                    start,
                    end,
                    rule: index,
                });
            }
        }
        self.merge(candidates)
    }

    /// Joins candidates that overlap into one finding over all of them.
    /// The finding takes the rule of the lowest group, then the earliest rule.
    fn merge(&self, mut candidates: Vec<Candidate>) -> Vec<Finding> {
        candidates.sort_by_key(|candidate| (candidate.start, candidate.end));
        let mut merged: Vec<Candidate> = Vec::new();
        for candidate in candidates {
            match merged.last_mut() {
                // `<` and not `<=`: two findings that only touch stay apart.
                Some(last) if candidate.start < last.end => {
                    last.end = last.end.max(candidate.end);
                    if self.priority(candidate.rule) < self.priority(last.rule) {
                        last.rule = candidate.rule;
                    }
                }
                _ => merged.push(candidate),
            }
        }
        merged
            .into_iter()
            .map(|candidate| Finding {
                rule: self.rules[candidate.rule].id.clone(),
                group: self.rules[candidate.rule].group,
                start: candidate.start,
                end: candidate.end,
            })
            .collect()
    }

    fn priority(&self, rule: usize) -> (Group, usize) {
        (self.rules[rule].group, rule)
    }

    /// Replaces every finding in `text` with its marker.
    pub fn redact<'t>(&self, text: &'t str) -> Redacted<'t> {
        let findings = self.scan(text);
        if findings.is_empty() {
            return Redacted {
                text: Cow::Borrowed(text),
                findings,
            };
        }
        let mut redacted = String::with_capacity(text.len());
        let mut copied = 0;
        for finding in &findings {
            redacted.push_str(&text[copied..finding.start]);
            redacted.push_str(&marker(&finding.rule));
            copied = finding.end;
        }
        redacted.push_str(&text[copied..]);
        Redacted {
            text: Cow::Owned(redacted),
            findings,
        }
    }

    /// Whether this scanner was built for the group.
    pub(crate) fn has_group(&self, group: Group) -> bool {
        self.groups.contains(&group)
    }

    /// Whether a string under this JSON key is a secret by the key's name alone.
    pub(crate) fn key_names_a_secret(&self, key: &str) -> bool {
        self.key_rule && self.has_group(Group::Generic) && self.key_name.is_match(key)
    }

    /// Whether the config lists this exact value as never a finding.
    pub(crate) fn is_allowed(&self, value: &str) -> bool {
        self.allow.contains(value)
    }
}

fn custom_spec(rule: &CustomRule) -> (&str, Group, &str, Option<Check>) {
    (&rule.id, rule.group, &rule.pattern, None)
}

/// Fits a match to the markers it meets.
///
/// A match that lies inside one marker is `None`: that text was redacted
/// before. Any other match stays, grown to cover each marker it cuts into, so
/// no half of a marker is left behind. A marker next to a secret, or in the
/// middle of one, must not hide the secret.
///
/// `markers` are in text order and do not overlap, so a binary search finds
/// the first one that can matter.
fn around_markers(markers: &[(usize, usize)], start: usize, end: usize) -> Option<(usize, usize)> {
    let first = markers.partition_point(|&(_, marker_end)| marker_end <= start);
    let mut span = (start, end);
    for &(marker_start, marker_end) in &markers[first..] {
        if marker_start >= end {
            break;
        }
        if marker_start <= start && end <= marker_end {
            return None;
        }
        span = (span.0.min(marker_start), span.1.max(marker_end));
    }
    Some(span)
}

/// A rule id is `[a-z][a-z0-9_]*`, so a marker can show it and no rule matches a marker.
fn is_rule_id(id: &str) -> bool {
    let mut characters = id.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(rules: &[(&str, Group, &str)]) -> ScanConfig {
        ScanConfig {
            rules: rules
                .iter()
                .map(|(id, group, pattern)| CustomRule {
                    id: id.to_string(),
                    group: *group,
                    pattern: pattern.to_string(),
                })
                .collect(),
            ..ScanConfig::default()
        }
    }

    /// A scanner with these custom rules, for all groups.
    fn scanner(rules: &[(&str, Group, &str)]) -> Scanner {
        Scanner::new(&config(rules), &Group::ALL).unwrap()
    }

    const EMP: (&str, Group, &str) = ("emp", Group::Pii, r"EMP-\d{6}");

    fn finding(rule: &str, group: Group, start: usize, end: usize) -> Finding {
        Finding {
            rule: rule.into(),
            group,
            start,
            end,
        }
    }

    #[test]
    fn finds_a_custom_rule() {
        let found = scanner(&[EMP]).scan("id EMP-123456 ok");
        assert_eq!(found, [finding("emp", Group::Pii, 3, 13)]);
    }

    #[test]
    fn redacts_with_the_marker() {
        let redacted = scanner(&[EMP]).redact("id EMP-123456 ok");
        assert_eq!(redacted.text, "id [REDACTED:emp] ok");
        assert_eq!(redacted.findings, [finding("emp", Group::Pii, 3, 13)]);
    }

    #[test]
    fn clean_text_is_borrowed() {
        let redacted = scanner(&[EMP]).redact("nothing here");
        assert!(matches!(redacted.text, Cow::Borrowed("nothing here")));
        assert!(redacted.findings.is_empty());
    }

    #[test]
    fn finds_every_match_of_a_rule() {
        let redacted = scanner(&[EMP]).redact("EMP-000001, EMP-000002");
        assert_eq!(redacted.text, "[REDACTED:emp], [REDACTED:emp]");
    }

    #[test]
    fn secret_group_limits_the_span() {
        let redacted = scanner(&[("pw", Group::Generic, r"pw=(?P<secret>\w+)")]).redact("pw=abc;");
        assert_eq!(redacted.text, "pw=[REDACTED:pw];");
    }

    #[test]
    fn empty_secret_span_is_no_finding() {
        let found = scanner(&[("k", Group::Generic, r"k=(?P<secret>\w*)")]).scan("k=");
        assert!(found.is_empty());
    }

    #[test]
    fn overlapping_findings_merge_under_the_higher_group() {
        let scanner = scanner(&[("a", Group::Pii, "abcd"), ("b", Group::Secret, "cdef")]);
        assert_eq!(
            scanner.scan("xabcdefx"),
            [finding("b", Group::Secret, 1, 7)]
        );
        assert_eq!(scanner.redact("xabcdefx").text, "x[REDACTED:b]x");
    }

    #[test]
    fn same_group_overlap_takes_the_first_rule() {
        let scanner = scanner(&[("a", Group::Pii, "abcd"), ("b", Group::Pii, "cdef")]);
        assert_eq!(scanner.scan("xabcdefx"), [finding("a", Group::Pii, 1, 7)]);
    }

    #[test]
    fn a_chain_of_overlaps_is_one_finding() {
        let scanner = scanner(&[
            ("a", Group::Pii, "abc"),
            ("b", Group::Pii, "cde"),
            ("c", Group::Generic, "efg"),
        ]);
        assert_eq!(
            scanner.scan("abcdefg"),
            [finding("c", Group::Generic, 0, 7)]
        );
    }

    #[test]
    fn touching_findings_stay_apart() {
        let scanner = scanner(&[("a", Group::Pii, "ab"), ("b", Group::Pii, "cd")]);
        assert_eq!(scanner.redact("abcd").text, "[REDACTED:a][REDACTED:b]");
    }

    #[test]
    fn allow_list_skips_exact_values() {
        let mut config = config(&[EMP]);
        config.allow = vec!["EMP-000000".into()];
        let scanner = Scanner::new(&config, &Group::ALL).unwrap();
        assert_eq!(
            scanner.scan("EMP-000000 EMP-123456"),
            [finding("emp", Group::Pii, 11, 21)]
        );
    }

    #[test]
    fn groups_select_rules() {
        let scanner = Scanner::new(&config(&[EMP]), &[Group::Secret]).unwrap();
        assert!(scanner.scan("id EMP-123456 ok").is_empty());
        assert!(scanner.has_group(Group::Secret));
        assert!(!scanner.has_group(Group::Pii));
    }

    #[test]
    fn disable_turns_a_rule_off() {
        let mut config = config(&[EMP]);
        config.disable = vec!["emp".into()];
        let scanner = Scanner::new(&config, &Group::ALL).unwrap();
        assert!(scanner.scan("id EMP-123456 ok").is_empty());
    }

    #[test]
    fn marker_text_is_never_a_finding() {
        let scanner = scanner(&[("r", Group::Generic, "REDACTED"), ("e", Group::Pii, "emp")]);
        assert!(scanner.scan("[REDACTED:emp]").is_empty());

        let once = scanner.redact("x REDACTED y EMP z emp").text.into_owned();
        assert_eq!(once, "x [REDACTED:r] y EMP z [REDACTED:e]");
        let twice = scanner.redact(&once).text.into_owned();
        assert_eq!(twice, once);
    }

    #[test]
    fn keeps_character_boundaries() {
        let scanner = scanner(&[EMP]);
        let text = "é EMP-123456 日本";
        assert_eq!(scanner.scan(text), [finding("emp", Group::Pii, 3, 13)]);
        assert_eq!(scanner.redact(text).text, "é [REDACTED:emp] 日本");
    }

    #[test]
    fn a_scanner_without_rules_finds_nothing() {
        let scanner = Scanner::new(&ScanConfig::default(), &[]).unwrap();
        assert!(scanner.scan("id EMP-123456 ok").is_empty());
    }

    #[test]
    fn config_errors_name_the_rule() {
        let error = Scanner::new(&config(&[("emp", Group::Pii, "(")]), &Group::ALL).unwrap_err();
        assert!(matches!(error, Error::InvalidPattern { .. }), "{error:?}");
        assert!(error.to_string().contains("emp"), "{error}");

        let error = Scanner::new(&config(&[("Bad-Id", Group::Pii, "x")]), &Group::ALL).unwrap_err();
        assert!(matches!(error, Error::InvalidRuleId { .. }), "{error:?}");
        assert!(error.to_string().contains("Bad-Id"), "{error}");

        let error = Scanner::new(&config(&[EMP, EMP]), &Group::ALL).unwrap_err();
        assert!(matches!(error, Error::DuplicateRule { .. }), "{error:?}");
        assert!(error.to_string().contains("emp"), "{error}");

        let mut unknown = config(&[EMP]);
        unknown.disable = vec!["nope".into()];
        let error = Scanner::new(&unknown, &Group::ALL).unwrap_err();
        assert!(matches!(error, Error::UnknownRule { .. }), "{error:?}");
        assert!(error.to_string().contains("nope"), "{error}");
    }

    #[test]
    fn a_bad_rule_outside_the_groups_still_fails() {
        let result = Scanner::new(&config(&[("emp", Group::Pii, "(")]), &[Group::Secret]);
        assert!(matches!(result, Err(Error::InvalidPattern { .. })));
    }

    #[test]
    fn rule_ids_start_with_a_letter() {
        for id in ["", "1a", "_a", "a-b", "A"] {
            let result = Scanner::new(&config(&[(id, Group::Pii, "x")]), &Group::ALL);
            assert!(matches!(result, Err(Error::InvalidRuleId { .. })), "{id}");
        }
        assert!(Scanner::new(&config(&[("a1_b", Group::Pii, "x")]), &Group::ALL).is_ok());
    }

    #[test]
    fn scanner_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Scanner>();
    }

    // ---- Review fixes: markers next to a secret, and slow inputs ----

    fn builtin(groups: &[Group]) -> Scanner {
        Scanner::new(&ScanConfig::default(), groups).unwrap()
    }

    #[test]
    fn a_marker_next_to_a_secret_does_not_hide_it() {
        let all = builtin(&Group::ALL);
        for (text, expected) in [
            (
                "api_key=abcd1234&next=[REDACTED:jwt] x",
                "api_key=[REDACTED:generic_assignment] x",
            ),
            (
                "password=hunter2[REDACTED:email] x",
                "password=[REDACTED:generic_assignment] x",
            ),
            (
                "postgres://app:hunter2[REDACTED:x]@db/x",
                "postgres://app:[REDACTED:url_credentials]@db/x",
            ),
        ] {
            let once = all.redact(text).text.into_owned();
            assert_eq!(once, expected);
            // And the result is stable.
            assert_eq!(all.redact(&once).text, once);
        }
    }

    #[test]
    fn a_marker_inside_a_key_block_does_not_hide_the_key() {
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let text = format!(
            "-----BEGIN PRIVATE KEY-----\n[REDACTED:email]\n{body}\n-----END PRIVATE KEY-----"
        );
        let out = builtin(&[Group::Secret]).redact(&text).text.into_owned();
        assert_eq!(out, "[REDACTED:private_key]");
    }

    #[test]
    fn a_finding_that_cuts_into_a_marker_takes_the_whole_marker() {
        // The rule matches the last letters of the marker and the word after it.
        let scanner = scanner(&[("tail", Group::Secret, r"mail\]secret")]);
        let out = scanner
            .redact("a [REDACTED:email]secret b")
            .text
            .into_owned();
        assert_eq!(out, "a [REDACTED:tail] b");
    }

    /// Runs one scan and fails when it takes longer than the limit.
    /// The limits are far above a linear scan in a debug build and far below a quadratic one.
    fn assert_scans_within(scanner: &Scanner, text: &str, limit_ms: u128) {
        let started = std::time::Instant::now();
        let findings = scanner.scan(text);
        let took = started.elapsed().as_millis();
        assert!(
            took < limit_ms,
            "{} findings in {took} ms, limit {limit_ms} ms",
            findings.len()
        );
    }

    #[test]
    fn many_key_headers_without_an_end_scan_in_linear_time() {
        let text = "-----BEGIN PRIVATE KEY-----\n".repeat(400_000 / 28);
        assert_scans_within(&builtin(&[Group::Secret]), &text, 1500);
    }

    #[test]
    fn many_emails_without_a_space_scan_in_linear_time() {
        let text = "a@b.co;".repeat(400_000 / 7);
        assert_scans_within(&builtin(&Group::ALL), &text, 1500);
    }

    #[test]
    fn many_markers_scan_in_linear_time() {
        let text = "[REDACTED:x] a@b.co ".repeat(800_000 / 20);
        assert_scans_within(&builtin(&Group::ALL), &text, 3000);
    }
}

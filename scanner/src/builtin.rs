//! The built-in rule table.

use crate::Group;
use crate::check::{
    Check, email_context, high_entropy, jwt_header, not_placeholder, payment_card, phone_shape,
};

/// One built-in rule, before its pattern is compiled.
pub(crate) struct RuleSpec {
    pub id: &'static str,
    pub group: Group,
    /// A capture group named `secret` limits the part that is redacted.
    pub pattern: &'static str,
    /// Confirms a match. `None` accepts every match.
    pub check: Option<Check>,
}

/// Names that mark a value as a secret. A macro, so `concat!` can build a pattern from it.
macro_rules! secret_name {
    () => {
        r"password|passwd|secret[_-]?key|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credentials?"
    };
}

/// The same names, for the JSON key check.
pub(crate) const SECRET_NAME: &str = secret_name!();

/// What may stand directly before a token that starts with letters a word can
/// also hold, like `sk_` or `xapp`: the start of the text, a character that is
/// not an ASCII letter or digit, or an escaped line break or tab. The token
/// itself goes into the `secret` group, so the guard is not redacted.
///
/// `\b` cannot do this job. In serialized JSON a line break is the two
/// characters `\` and `n`, and `n` is a word character. A letter that is not
/// ASCII, like `は`, is one too.
macro_rules! word_start {
    () => {
        r"(?:^|[^A-Za-z0-9]|\\[nrt])"
    };
}

/// A quote as plain text holds it, or as serialized JSON holds it (`\"`). Optional.
macro_rules! quote {
    () => {
        r#"\\?["']?"#
    };
}

/// For a rule that reads a whole run of characters: skips an escaped line
/// break or tab in front of the run, so its letter is not taken for a part of it.
macro_rules! after_escape {
    () => {
        r"(?:\\[nrt]|(?-u:\b))"
    };
}

const fn secret(id: &'static str, pattern: &'static str, check: Option<Check>) -> RuleSpec {
    RuleSpec {
        id,
        group: Group::Secret,
        pattern,
        check,
    }
}

/// The order matters: when two findings of one group overlap, the earlier rule names the marker.
///
/// Where the formats come from: the prefixes are in the vendors' own docs (AWS
/// IAM identifiers, GitHub token formats, Slack token types, Stripe API keys,
/// Anthropic admin keys). GitHub fine-grained tokens and Stripe, Google,
/// Anthropic, and OpenAI keys have no published length or character set. Those
/// rules follow the public gitleaks and trufflehog rules, with looser lengths,
/// so a vendor can grow a key without the rule going blind.
pub(crate) const BUILTIN: &[RuleSpec] = &[
    // AKIA is a long-term key, ASIA a temporary one. ABIA and ACCA are service credentials.
    // A key id holds capitals and digits only, so only those may not stand before it.
    secret(
        "aws_access_key_id",
        r"(?:^|[^A-Z0-9])(?P<secret>(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16})(?-u:\b)",
        None,
    ),
    // The key itself has no prefix: 40 base64 characters. Only its name gives it away.
    // The second name form is the one in the JSON output of the AWS tools: `SecretAccessKey`.
    secret(
        "aws_secret_access_key",
        concat!(
            r"(?i)(?:aws[a-z0-9_.-]{0,20}secret[a-z0-9_.-]{0,20}|secret[_-]?access[_-]?key)",
            quote!(),
            r"\s*[:=]\s*",
            quote!(),
            r"(?P<secret>[A-Za-z0-9+/]{40})"
        ),
        None,
    ),
    // First form: a stateless installation token, `ghs_<app id>_<JWT>`.
    // Second form: prefix and 36 characters. GitHub says to plan for up to 255.
    // These prefixes, and the ones of the next rules without a guard, do not
    // occur inside words, so the token is found whatever stands before it.
    secret(
        "github_token",
        r"(?:ghs_[A-Za-z0-9]+_eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+|(?:ghp|gho|ghu|ghr|ghs)_[A-Za-z0-9]{36,255})",
        None,
    ),
    secret(
        "github_fine_grained_token",
        r"github_pat_[A-Za-z0-9_]{36,255}",
        None,
    ),
    // Covers bot, user, app, workflow, and rotated tokens (`xoxe.xoxp-1-...`).
    secret(
        "slack_token",
        concat!(
            word_start!(),
            r"(?P<secret>(?:xox[abeoprs]|xapp|xwfp)[-.][A-Za-z0-9.-]{10,})"
        ),
        None,
    ),
    // Secret and restricted keys, also for organizations, and webhook signing secrets.
    secret(
        "stripe_key",
        concat!(
            word_start!(),
            r"(?P<secret>(?:sk|rk)_(?:org_)?(?:live|test)_[A-Za-z0-9]{10,255}|whsec_[A-Za-z0-9]{24,})"
        ),
        None,
    ),
    secret("google_api_key", r"AIza[A-Za-z0-9_-]{35}", None),
    // `sk-ant-api03-`, `sk-ant-admin01-`, and later generations of the same shape.
    secret(
        "anthropic_api_key",
        r"sk-ant-[a-z0-9]+-[A-Za-z0-9_-]{32,}",
        None,
    ),
    // Every key form holds `T3BlbkFJ`, the base64 text of "OpenAI". It keeps
    // the rule away from other things that start with `sk-`.
    secret(
        "openai_api_key",
        r"sk-(?:(?:proj|svcacct|admin|service)-)?[A-Za-z0-9_-]{20,}T3BlbkFJ[A-Za-z0-9_-]{20,}",
        None,
    ),
    // First form: from BEGIN to END. The part between them holds no run of
    // five dashes, so a block ends at its own END and never runs into another
    // header. That also keeps the scan linear on text with many headers.
    // Second form: a block that was cut off. BEGIN, then the base64 body as far
    // as it goes. `\\[nr]` is a line break in its escaped form, as JSON text holds it.
    secret(
        "private_key",
        r"(?s)-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----(?:[^-]|-{1,4}[^-])*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----|-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----(?:[A-Za-z0-9+/=\s]|\\[nr])+",
        None,
    ),
    // Header and payload are JSON objects, so in base64url both start with `eyJ`.
    secret(
        "jwt",
        r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
        Some(jwt_header),
    ),
    // `scheme://user:password@host`. Only the password is the finding.
    // Neither part holds a quote, a bracket, a backslash, `?`, or `#`. Without
    // that, a URL with a port and an `@` later in the text would count:
    // `"http://localhost:8080","to":"admin@example.com"`.
    secret(
        "url_credentials",
        r#"(?i)[a-z][a-z0-9+.-]*://[^\s/:@"'<>\\`?#]*:(?P<secret>[^\s/@"'<>\\`?#]+)@"#,
        Some(not_placeholder),
    ),
    secret(
        "authorization_header",
        concat!(
            r"(?i)authorization",
            quote!(),
            r"\s*[:=]\s*",
            quote!(),
            r"(?:bearer|basic|token)\s+(?P<secret>[A-Za-z0-9._~+/=-]{8,})"
        ),
        Some(not_placeholder),
    ),
    // ---- Generic: guesses from context ----
    // `name = value` or `"name": "value"`, where the name ends with a word from
    // `secret_name!`. So `max_tokens` and `tokenizer` do not count.
    RuleSpec {
        id: "generic_assignment",
        group: Group::Generic,
        // The value ends before an escaped line break or quote. Any other backslash is part of it.
        pattern: concat!(
            r"(?i)[a-z0-9_.-]*(?:",
            secret_name!(),
            r")",
            quote!(),
            r"\s*[:=]\s*",
            quote!(),
            r#"(?P<secret>(?:[^\s"',;\\]|\\[^nrt"'\s]){6,})"#
        ),
        check: Some(not_placeholder),
    },
    // A long run of base64 characters. The entropy check drops words, paths, and hex.
    RuleSpec {
        id: "high_entropy_string",
        group: Group::Generic,
        pattern: r"(?:\\[nrt])?(?P<secret>[A-Za-z0-9+/_-]{32,}={0,2})",
        check: Some(high_entropy),
    },
    // ---- Personal data ----
    RuleSpec {
        id: "email",
        group: Group::Pii,
        pattern: concat!(
            after_escape!(),
            r"(?P<secret>[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,})(?-u:\b)"
        ),
        check: Some(email_context),
    },
    // International format only: `+`, a country code, then groups of digits.
    RuleSpec {
        id: "phone_number",
        group: Group::Pii,
        pattern: r"\+[1-9][0-9]{0,3}(?:[ .-]?\(?[0-9]{1,4}\)?){1,5}",
        check: Some(phone_shape),
    },
    // 13 to 19 digits, with single spaces or dashes between them.
    RuleSpec {
        id: "payment_card",
        group: Group::Pii,
        pattern: concat!(
            after_escape!(),
            r"(?P<secret>[0-9](?:[ -]?[0-9]){12,18})(?-u:\b)"
        ),
        check: Some(payment_card),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CustomRule, Error, ScanConfig, Scanner};

    // Token-shaped test values are put together at run time. No complete token
    // literal is in the source, so a host's push protection has nothing to reject.

    fn secrets() -> Scanner {
        Scanner::new(&ScanConfig::default(), &[Group::Secret]).unwrap()
    }

    /// The rule ids that the `secret` rules find, in text order.
    fn only(text: &str) -> Vec<String> {
        secrets()
            .scan(text)
            .into_iter()
            .map(|finding| finding.rule)
            .collect()
    }

    fn redacted(text: &str) -> String {
        secrets().redact(text).text.into_owned()
    }

    const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";

    fn github_token() -> String {
        format!("ghp_{}", "A".repeat(36))
    }

    #[test]
    fn aws_access_key_id() {
        assert_eq!(only("key AKIAIOSFODNN7EXAMPLE end"), ["aws_access_key_id"]);
        assert_eq!(only("ASIAIOSFODNN7EXAMPLE"), ["aws_access_key_id"]);
        // 19 characters.
        assert!(only("AKIAIOSFODNN7EXAMPL").is_empty());
        // No word boundary before the prefix.
        assert!(only("XAKIAIOSFODNN7EXAMPLE").is_empty());
    }

    #[test]
    fn aws_secret_access_key() {
        let text = "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        assert_eq!(
            redacted(text),
            "aws_secret_access_key = [REDACTED:aws_secret_access_key]"
        );
        assert_eq!(
            redacted("AWS_SECRET_ACCESS_KEY=\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\""),
            "AWS_SECRET_ACCESS_KEY=\"[REDACTED:aws_secret_access_key]\""
        );
        assert!(only("checksum = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY").is_empty());
    }

    #[test]
    fn github_tokens() {
        for prefix in ["ghp", "gho", "ghu", "ghr", "ghs"] {
            let token = format!("{prefix}_{}", "A".repeat(36));
            assert_eq!(only(&format!("t {token} t")), ["github_token"], "{prefix}");
        }
        // The newer installation token carries a JWT. It is one finding over the whole value.
        let stateless = format!("ghs_{}_{}", "12345", JWT);
        let found = secrets().scan(&stateless);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "github_token");
        assert_eq!((found[0].start, found[0].end), (0, stateless.len()));

        assert!(only(&format!("ghp_{}", "A".repeat(35))).is_empty());
        assert_eq!(
            only(&format!("github_pat_{}", "a1_".repeat(28))),
            ["github_fine_grained_token"]
        );
    }

    #[test]
    fn slack_tokens() {
        let bot = format!("xoxb-{}-{}", "1234567890", "a".repeat(24));
        let rotated = format!("xoxe.xoxp-1-{}", "A".repeat(40));
        let app = format!("xapp-1-{}", "A".repeat(20));
        for token in [bot, rotated, app] {
            assert_eq!(only(&token), ["slack_token"], "{}", &token[..6]);
        }
        assert!(only("xoxb-short").is_empty());
    }

    #[test]
    fn stripe_keys() {
        let body = "a1B2".repeat(6);
        let keys = [
            format!("sk_{}_{body}", "live"),
            format!("rk_{}_{body}", "test"),
            format!("sk_org_{}_{body}", "live"),
            format!("whsec_{}", "a1B2".repeat(8)),
        ];
        for key in keys {
            assert_eq!(only(&key), ["stripe_key"], "{}", &key[..7]);
        }
        assert!(only(&format!("sk_{}_{}", "live", "abc")).is_empty());
    }

    #[test]
    fn google_api_key() {
        // 35 characters after the prefix.
        assert_eq!(
            only(&format!("AIza{}abc", "a-_1".repeat(8))),
            ["google_api_key"]
        );
        assert!(only(&format!("AIza{}ab", "a-_1".repeat(8))).is_empty());
    }

    #[test]
    fn anthropic_api_key() {
        assert_eq!(
            only(&format!("sk-ant-{}-{}", "api03", "a".repeat(40))),
            ["anthropic_api_key"]
        );
        assert!(only(&format!("sk-ant-{}", "short")).is_empty());
    }

    #[test]
    fn openai_api_key() {
        let mark = ["T3Blbk", "FJ"].concat();
        let legacy = format!("sk-{}{mark}{}", "a".repeat(20), "b".repeat(20));
        let project = format!("sk-proj-{}{mark}{}", "a_-1".repeat(15), "b".repeat(60));
        assert_eq!(only(&legacy), ["openai_api_key"]);
        assert_eq!(only(&project), ["openai_api_key"]);
        // A CSS class name has the prefix and nothing else.
        assert!(only("sk-spinner-wave-container-large-enough").is_empty());
    }

    #[test]
    fn private_key_blocks() {
        let block = "-----BEGIN RSA PRIVATE KEY-----\nMIIE\nabcd\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            redacted(&format!("a\n{block}\nb")),
            "a\n[REDACTED:private_key]\nb"
        );

        // Inside JSON text a line break is the two characters `\` and `n`.
        let escaped = block.replace('\n', "\\n");
        assert_eq!(
            redacted(&format!("x {escaped} y")),
            "x [REDACTED:private_key] y"
        );

        let pgp = "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: x\n\nlQOY\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----";
        assert_eq!(redacted(pgp), "[REDACTED:private_key]");

        // A block that was cut off has no END line. Its body is still redacted.
        let cut = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n";
        assert_eq!(only(cut), ["private_key"]);

        let public = "-----BEGIN PUBLIC KEY-----\nabc\n-----END PUBLIC KEY-----";
        assert!(only(public).is_empty());
    }

    #[test]
    fn jwt() {
        assert_eq!(only(&format!("token={JWT} ok")), ["jwt"]);
        // The first part decodes to {"foo":"bar"}: no `alg`.
        assert!(only("eyJmb28iOiJiYXIifQ.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz").is_empty());
        // Two parts only.
        assert!(only("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0").is_empty());
    }

    #[test]
    fn url_credentials() {
        assert_eq!(
            redacted("postgres://app:hunter2@db/x"),
            "postgres://app:[REDACTED:url_credentials]@db/x"
        );
        assert_eq!(
            redacted("redis://:pw123456@cache:6379"),
            "redis://:[REDACTED:url_credentials]@cache:6379"
        );
        for clean in [
            "https://example.com:8080/path@x",
            "https://user@host/x",
            "https://u:${PASSWORD}@host/",
        ] {
            assert!(only(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn authorization_header() {
        assert_eq!(
            redacted("Authorization: Bearer abcdefgh12345678"),
            "Authorization: Bearer [REDACTED:authorization_header]"
        );
        assert_eq!(
            only(r#"{"authorization": "Basic dXNlcjpwYXNz"}"#),
            ["authorization_header"]
        );
        for clean in [
            "Authorization required: Bearer tokens only",
            "authorization: bearer",
        ] {
            assert!(only(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn custom_rule_may_not_reuse_a_builtin_id() {
        let config = ScanConfig {
            rules: vec![CustomRule {
                id: "jwt".into(),
                group: Group::Pii,
                pattern: "x".into(),
            }],
            ..ScanConfig::default()
        };
        let result = Scanner::new(&config, &Group::ALL);
        assert!(matches!(result, Err(Error::DuplicateRule { .. })));
    }

    #[test]
    fn a_builtin_rule_can_be_disabled() {
        let config = ScanConfig {
            disable: vec!["jwt".into()],
            ..ScanConfig::default()
        };
        let scanner = Scanner::new(&config, &[Group::Secret]).unwrap();
        assert!(scanner.scan(JWT).is_empty());
        assert_eq!(scanner.scan(&github_token()).len(), 1);
    }

    #[test]
    fn every_builtin_pattern_compiles_and_ids_are_unique() {
        assert!(Scanner::new(&ScanConfig::default(), &Group::ALL).is_ok());
        let mut ids: Vec<&str> = BUILTIN.iter().map(|spec| spec.id).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }

    // ---- Generic and personal-data rules ----

    fn all() -> Scanner {
        Scanner::new(&ScanConfig::default(), &Group::ALL).unwrap()
    }

    fn only_all(text: &str) -> Vec<String> {
        all()
            .scan(text)
            .into_iter()
            .map(|finding| finding.rule)
            .collect()
    }

    fn redacted_all(text: &str) -> String {
        all().redact(text).text.into_owned()
    }

    #[test]
    fn generic_assignment() {
        assert_eq!(
            redacted_all("DB_PASSWORD=hunter2"),
            "DB_PASSWORD=[REDACTED:generic_assignment]"
        );
        assert_eq!(
            redacted_all(r#""api_key": "abc123def""#),
            r#""api_key": "[REDACTED:generic_assignment]""#
        );
        assert_eq!(
            redacted_all("client-secret: s3cr3t-value"),
            "client-secret: [REDACTED:generic_assignment]"
        );
        for clean in [
            "max_tokens: 4096",
            "tokenizer = gpt2-large",
            "secret_name: prod-db",
            "password = ${DB_PASSWORD}",
            "token = get_token()",
            "PWD=/home/user/project",
            "the password: it is long",
            "password: abc",
        ] {
            assert!(only_all(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn high_entropy_string() {
        assert_eq!(
            only_all("key wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY end"),
            ["high_entropy_string"]
        );
        assert!(only_all("da39a3ee5e6b4b0d3255bfef95601890afd80709").is_empty());
        assert!(only_all("src/components/agents/RotateApiKeyDialog.tsx").is_empty());
    }

    #[test]
    fn email() {
        assert_eq!(
            redacted_all("mail jane.doe+x@example.co.uk now"),
            "mail [REDACTED:email] now"
        );
        assert!(only_all("user@localhost").is_empty());
        assert!(only_all("git@github.com:org/repo.git").is_empty());
    }

    #[test]
    fn url_password_keeps_its_host() {
        assert_eq!(
            redacted_all("postgres://app:hunter2@db.example.com/x"),
            "postgres://app:[REDACTED:url_credentials]@db.example.com/x"
        );
    }

    #[test]
    fn phone_number() {
        assert_eq!(
            redacted_all("call +1 (415) 555-0132 now"),
            "call [REDACTED:phone_number] now"
        );
        assert_eq!(only_all("+44 20 7946 0958"), ["phone_number"]);
        for clean in ["UTC+0530", "2+2=4", "x+12345678901", "+1"] {
            assert!(only_all(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn payment_card() {
        assert_eq!(
            redacted_all("card 4111 1111 1111 1111 ok"),
            "card [REDACTED:payment_card] ok"
        );
        assert_eq!(only_all("4111-1111-1111-1111"), ["payment_card"]);
        for clean in [
            "1703318400000",
            "4111 1111 1111 1112",
            "id 12345678901234567890123",
        ] {
            assert!(only_all(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn a_token_in_an_assignment_takes_the_secret_rule() {
        let found = all().scan(&format!("GITHUB_TOKEN={}", github_token()));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rule, "github_token");
    }

    #[test]
    fn secret_group_alone_ignores_generic_and_pii() {
        assert!(only("DB_PASSWORD=hunter2 jane@example.com 4111 1111 1111 1111").is_empty());
    }

    #[test]
    fn groups_are_in_table_order() {
        // Secret rules come first, so they win a tie inside one finding.
        let groups: Vec<Group> = BUILTIN.iter().map(|spec| spec.group).collect();
        let mut sorted = groups.clone();
        sorted.sort();
        assert_eq!(groups, sorted);
    }

    // ---- Review fixes: what stands next to a secret ----

    /// One value for every `secret` rule that starts with a fixed prefix, and
    /// the id of its rule. Each value is put together at run time.
    fn prefixed_secrets() -> Vec<(&'static str, String)> {
        vec![
            ("aws_access_key_id", "AKIAIOSFODNN7EXAMPLE".to_string()),
            ("github_token", github_token()),
            (
                "github_fine_grained_token",
                format!("github_pat_{}", "a1_".repeat(28)),
            ),
            (
                "slack_token",
                format!("xoxb-{}-{}", "1234567890", "a".repeat(24)),
            ),
            ("stripe_key", format!("sk_{}_{}", "live", "a1B2".repeat(6))),
            ("google_api_key", format!("AIza{}abc", "a-_1".repeat(8))),
            (
                "anthropic_api_key",
                format!("sk-ant-{}-{}", "api03", "c".repeat(40)),
            ),
            (
                "openai_api_key",
                format!(
                    "sk-{}{}{}",
                    "d".repeat(20),
                    ["T3Blbk", "FJ"].concat(),
                    "e".repeat(20)
                ),
            ),
            ("jwt", JWT.to_string()),
        ]
    }

    #[test]
    fn a_secret_is_found_after_an_escaped_line_break() {
        // Serialized JSON holds a line break as the two characters `\` and `n`.
        for (rule, value) in prefixed_secrets() {
            for escape in [r"\n", r"\r\n", r"\t"] {
                let text = format!("deploy key:{escape}{value}{escape}done");
                assert_eq!(only(&text), [rule], "{rule} after {escape}");
                assert_eq!(
                    redacted(&text),
                    format!("deploy key:{escape}[REDACTED:{rule}]{escape}done"),
                    "{rule} after {escape}"
                );
            }
        }
    }

    #[test]
    fn a_secret_is_found_next_to_letters_that_are_not_ascii() {
        for (rule, value) in prefixed_secrets() {
            for (before, after) in [("トークンは", "です"), ("clé", "é"), ("密钥", "。")]
            {
                let text = format!("{before}{value}{after}");
                assert_eq!(
                    redacted(&text),
                    format!("{before}[REDACTED:{rule}]{after}"),
                    "{rule} in {before}…{after}"
                );
            }
        }
    }

    #[test]
    fn a_secret_is_found_after_an_underscore() {
        for (rule, value) in prefixed_secrets() {
            assert_eq!(only(&format!("MY_{value}")), [rule], "{rule}");
        }
    }

    #[test]
    fn a_prefix_inside_a_word_is_not_a_secret() {
        for clean in [
            "task_test_configuration",
            "disk_live_migration1",
            "dropboxapp.example.com.internal",
            "XAKIAIOSFODNN7EXAMPLE",
        ] {
            assert!(only(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn named_secrets_are_found_in_escaped_json() {
        let key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        // A serialized credentials file, and the same as serialized JSON inside a string.
        let file = format!(
            r"[default]\naws_access_key_id = AKIAIOSFODNN7EXAMPLE\naws_secret_access_key = {key}\n"
        );
        assert_eq!(only(&file), ["aws_access_key_id", "aws_secret_access_key"]);
        let nested = format!(r#"{{\"aws_secret_access_key\":\"{key}\"}}"#);
        assert_eq!(
            redacted(&nested),
            r#"{\"aws_secret_access_key\":\"[REDACTED:aws_secret_access_key]\"}"#
        );

        let http = r"GET / HTTP/1.1\r\nAuthorization: Bearer abcdefgh12345678\r\nHost: x";
        assert_eq!(
            redacted(http),
            r"GET / HTTP/1.1\r\nAuthorization: Bearer [REDACTED:authorization_header]\r\nHost: x"
        );
        let nested = r#"{\"Authorization\":\"Bearer abcdefgh12345678\"}"#;
        assert_eq!(
            redacted(nested),
            r#"{\"Authorization\":\"Bearer [REDACTED:authorization_header]\"}"#
        );
    }

    #[test]
    fn aws_secret_key_is_found_under_its_json_name() {
        // The shape of `aws iam create-access-key` output.
        let key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let text = format!(
            r#"{{"AccessKey":{{"AccessKeyId":"AKIAIOSFODNN7EXAMPLE","SecretAccessKey":"{key}"}}}}"#
        );
        assert_eq!(
            redacted(&text),
            r#"{"AccessKey":{"AccessKeyId":"[REDACTED:aws_access_key_id]","SecretAccessKey":"[REDACTED:aws_secret_access_key]"}}"#
        );
        assert_eq!(
            only(&format!("secret_access_key: {key}")),
            ["aws_secret_access_key"]
        );
    }

    #[test]
    fn url_credentials_stay_inside_one_url() {
        // A port, and an `@` later in the text, are not a user and a password.
        for clean in [
            r#"{"server":"http://localhost:8080","contact":"admin@example.com"}"#,
            r#"{"registry":"https://registry.npmjs.org:443","pkg":"@types/node"}"#,
            "<http://localhost:3000> <admin@example.com>",
            "`http://localhost:3000` mail `a@example.com`",
            "http://localhost:8080?to=admin@example.com",
            "http://localhost:8080#admin@example.com",
        ] {
            assert!(only(clean).is_empty(), "{clean}");
            assert_eq!(redacted(clean), clean);
        }
    }

    #[test]
    fn url_password_may_hold_odd_characters() {
        for (text, expected) in [
            (
                "postgres://app:pa(ss@db/x",
                "postgres://app:[REDACTED:url_credentials]@db/x",
            ),
            (
                "postgres://app:$ecret!99@db/x",
                "postgres://app:[REDACTED:url_credentials]@db/x",
            ),
            (
                "ß postgres://app:hunter2@db/x",
                "ß postgres://app:[REDACTED:url_credentials]@db/x",
            ),
        ] {
            assert_eq!(redacted(text), expected);
        }
    }

    #[test]
    fn generic_and_pii_rules_work_in_escaped_text() {
        // Each finding ends where the escaped line break starts, so the text stays valid.
        for (text, expected) in [
            (
                r"x\nDB_PASSWORD=hunter2-value\nPORT=1",
                r"x\nDB_PASSWORD=[REDACTED:generic_assignment]\nPORT=1",
            ),
            (
                r#"{\"password\":\"hunter2-value\"}"#,
                r#"{\"password\":\"[REDACTED:generic_assignment]\"}"#,
            ),
            (
                r"to:\njane.doe@example.com\nbye",
                r"to:\n[REDACTED:email]\nbye",
            ),
            (
                r"card:\n4111 1111 1111 1111\nbye",
                r"card:\n[REDACTED:payment_card]\nbye",
            ),
            (
                r"call:\n+1 (415) 555-0132\nbye",
                r"call:\n[REDACTED:phone_number]\nbye",
            ),
            (
                r"blob:\nZx8Qp2Lm9Vr4Tn7Kc1Hs6Wd3Jf0Bg5Ya\nbye",
                r"blob:\n[REDACTED:high_entropy_string]\nbye",
            ),
        ] {
            assert_eq!(redacted_all(text), expected);
        }
    }

    #[test]
    fn generic_and_pii_rules_work_next_to_letters_that_are_not_ascii() {
        for (text, expected) in [
            (
                "連絡先はjane.doe@example.comです",
                "連絡先は[REDACTED:email]です",
            ),
            (
                "電話は+1 (415) 555-0132です",
                "電話は[REDACTED:phone_number]です",
            ),
            (
                "カードは4111 1111 1111 1111です",
                "カードは[REDACTED:payment_card]です",
            ),
        ] {
            assert_eq!(redacted_all(text), expected);
        }
        assert_eq!(
            only_all("パスワードDB_PASSWORD=hunter2-value"),
            ["generic_assignment"]
        );
    }

    #[test]
    fn a_password_with_a_backslash_is_redacted_whole() {
        assert_eq!(
            redacted_all(r"DB_PASSWORD=ab\cdefgh x"),
            "DB_PASSWORD=[REDACTED:generic_assignment] x"
        );
    }

    #[test]
    fn real_passwords_are_not_taken_for_code() {
        for text in [
            "DB_PASSWORD=Tr0ub(dor&3",
            "password: $2b$12$abcdefghijklmnopqrstuv",
            "DB_PASSWORD=$ecret!99",
        ] {
            assert_eq!(only_all(text), ["generic_assignment"], "{text}");
        }
        for clean in [
            "token = get_token()",
            "password = os.environ.get(KEY)",
            "DB_PASSWORD=${DB_PASSWORD}",
            "DB_PASSWORD=${DB_PASSWORD:-none}",
            "DB_PASSWORD=$DB_PASSWORD",
            "DB_PASSWORD=$(cat_secret_file)",
        ] {
            assert!(only_all(clean).is_empty(), "{clean}");
        }
    }

    #[test]
    fn a_private_key_block_does_not_run_past_another_header() {
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let block = format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----");
        // A header that is only mentioned, then a note, then a real block.
        let text = format!("docs name -----BEGIN PRIVATE KEY----- (note) then:\n{block}\nend");
        let out = redacted(&text);
        assert!(!out.contains(body), "{out}");
        assert!(out.contains("(note) then:"), "{out}");
        assert!(out.ends_with("[REDACTED:private_key]\nend"), "{out}");
    }
}

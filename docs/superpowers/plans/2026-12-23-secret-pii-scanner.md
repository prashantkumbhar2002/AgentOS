# Secret and PII Scanner Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a Rust library and command-line tool that finds secrets and personal data in text and JSON and replaces them with markers, then use it in the MCP gateway for the audit log, tool arguments, and tool results.

**Architecture:** `scanner` is a library crate with a rule table. A `RegexSet` pass selects the rules that can match a text, each selected rule runs in full, and an optional check function confirms each match. The gateway builds one `Scanner` per target (audit, arguments, results) and calls them from `proxy::Core`, which stays free of I/O.

**Tech Stack:** Rust stable, edition 2024. Scanner crates: `regex`, `serde`, `serde_json`, `toml`, `clap`, `anyhow` (binary only). Dev: `criterion`, `tempfile`.

**Spec:** `docs/superpowers/specs/2026-12-23-secret-pii-scanner-design.md`

This plan covers milestones 1 and 2 of the spec. Milestone 3 (Node addon) gets its own plan.

## Global Constraints

- Work on the branch `feat/scanner`. Commits use the git identity already set in the repo. No co-author trailer. Never push.
- Every commit passes `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`.
- Add crates with `cargo add` so the latest versions resolve.
- `scanner/src/lib.rs` starts with `#![forbid(unsafe_code)]`. The library has no network code and prints nothing.
- All patterns use the `regex` crate. No other regex engine.
- A `Finding` and a `JsonFinding` never hold the matched text.
- Redaction changes string content only. It never changes a JSON type, a key, or a number.
- Do not enable the `preserve_order` feature of `serde_json` in any crate. The gateway relies on sorted keys.
- No complete token literal in the repository, in code, tests, fixtures, or docs. Tests build token-shaped values at run time from pieces, for example `format!("ghp_{}", "A".repeat(36))`. Published vendor examples (`AKIAIOSFODNN7EXAMPLE`, `wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY`) and public test card numbers may appear as literals.
- The marker is `[REDACTED:<rule id>]`. A rule id matches `[a-z][a-z0-9_]*`.
- Tests compare JSON as parsed `serde_json::Value`. Lines that the gateway forwards unchanged are compared as strings.
- The existing gateway behaviour for a call without findings does not change. The 179 gateway tests stay green. An existing test changes only when this plan changes the behaviour it pins, and each such change gets a ledger ruling.

## Review Focus

1. A secret sits in escaped text inside a tool result: a text item that holds serialized JSON, or a private key whose line breaks are the two characters `\n`. The client gets the marker. Tests in Tasks 4 and 12.
2. A tool returns a 5 MB result with a token in the middle. The reply arrives intact with the marker, and the gateway does not stall. Test in Task 12.
3. An image result whose base64 `data` holds a token-shaped run. The bytes reach the client unchanged, while `structuredContent.data` with the same value is redacted. Tests in Tasks 6 and 12.
4. Text that already holds a marker, also with a custom rule that matches the marker's own letters. A second pass changes nothing. Tests in Tasks 3 and 8.
5. Non-ASCII characters next to a finding. Offsets stay on character boundaries, redaction does not panic, and the command line counts columns in characters. Tests in Tasks 3 and 7.

## File Structure

| File | Responsibility |
|---|---|
| `Cargo.toml` (root) | Workspace: `gateway`, `scanner` |
| `scanner/src/lib.rs` | Public API re-exports, `Group`, `Finding`, `marker` |
| `scanner/src/check.rs` | Pure check functions: Luhn, entropy, base64url, placeholder, context checks |
| `scanner/src/config.rs` | `ScanConfig`, `CustomRule` |
| `scanner/src/error.rs` | `Error` |
| `scanner/src/scanner.rs` | `Scanner`: build, `scan`, `redact` |
| `scanner/src/builtin.rs` | The built-in rule table |
| `scanner/src/json.rs` | `redact_json`, `JsonFinding`, skip paths, key-name rule |
| `scanner/src/main.rs` | The `scanner` binary |
| `scanner/tests/cli.rs`, `scanner/tests/properties.rs` | Command-line tests, corpus properties |
| `scanner/benches/scan.rs` | Criterion benchmark |
| `gateway/src/scan.rs` | `Scanners`: the three targets of the gateway |
| `gateway/src/config.rs`, `audit.rs`, `proxy.rs` | `[scan]` config, `findings`, wiring |

---

### Task 1: Workspace and scanner skeleton

**Files:**
- Create: `Cargo.toml` (root), `scanner/Cargo.toml`, `scanner/src/lib.rs`
- Move: `gateway/Cargo.lock` to `Cargo.lock`
- Modify: `.gitignore` (root), `gateway/README.md` (build path)

**Interfaces:**
- Produces, in `scanner`:

```rust
/// The order is the marker priority: `Secret` names a merged finding before `Generic`, then `Pii`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group { Secret, Generic, Pii }

impl Group { pub const ALL: [Group; 3]; }

/// One match. Offsets are bytes into the scanned text, always on character boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding { pub rule: String, pub group: Group, pub start: usize, pub end: usize }

/// `marker("email")` gives `[REDACTED:email]`.
pub fn marker(rule: &str) -> String;
```

- [ ] **Step 1: Create the workspace.** Root `Cargo.toml`: `[workspace]`, `resolver = "3"`, `members = ["gateway", "scanner"]`. Run `git mv gateway/Cargo.lock Cargo.lock`. Add `/target` to the root `.gitignore`.

- [ ] **Step 2: Create the package.** `cargo new --lib scanner`, edition 2024. Add `regex`, `serde` (feature `derive`), `serde_json`, `toml`, `clap` (feature `derive`), `anyhow`. Dev: `criterion`, `tempfile`.

- [ ] **Step 3: Verify the gateway in the workspace.**

Run: `cargo test -p mcp-gateway`
Expected: 179 tests pass (134 lib, 14 fake-server, 31 end-to-end).

- [ ] **Step 4: Write the failing tests** in `scanner/src/lib.rs`.

```rust
#[test] fn marker_names_the_rule() { assert_eq!(marker("email"), "[REDACTED:email]"); }
#[test] fn secret_sorts_first() { assert!(Group::Secret < Group::Generic && Group::Generic < Group::Pii); }
#[test] fn group_reads_from_snake_case() {
    assert_eq!(serde_json::from_str::<Group>("\"pii\"").unwrap(), Group::Pii);
    assert!(serde_json::from_str::<Group>("\"other\"").is_err());
}
```

- [ ] **Step 5: Run to verify it fails.** Run: `cargo test -p scanner`. Expected: FAIL, `marker` and `Group` not found.

- [ ] **Step 6: Implement** `Group`, `Finding`, `marker` in `scanner/src/lib.rs`.

- [ ] **Step 7: Run to verify it passes.** Run: `cargo test --workspace`. Expected: PASS, the 179 gateway tests and the 3 scanner tests.

- [ ] **Step 8: Fix the build path in `gateway/README.md`.** The binary is now `target/release/mcp-gateway` at the repository root. `cargo build --release -p mcp-gateway` builds it from any folder.

- [ ] **Step 9: Commit.** `git add -A && git commit -m "build: add a Cargo workspace and the scanner crate"`

---

### Task 2: Check functions

**Files:**
- Create: `scanner/src/check.rs`
- Modify: `scanner/src/lib.rs` (`mod check;`)

**Interfaces:**
- Produces, all `pub(crate)`:

```rust
/// A check sees the whole text, the range of the full regex match, and the range of the secret part.
pub(crate) type Check = fn(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;

pub(crate) fn luhn(digits: &str) -> bool;                 // input holds ASCII digits only
pub(crate) fn entropy(text: &str) -> f64;                 // Shannon entropy in bits per character
pub(crate) fn decode_base64url(text: &str) -> Option<Vec<u8>>;  // no padding expected; `=` padding accepted
pub(crate) fn is_placeholder(value: &str) -> bool;

// The checks the rule table names:
pub(crate) fn payment_card(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
pub(crate) fn jwt_header(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
pub(crate) fn high_entropy(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
pub(crate) fn not_placeholder(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
pub(crate) fn email_context(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
pub(crate) fn phone_shape(text: &str, whole: Range<usize>, secret: Range<usize>) -> bool;
```

- `is_placeholder` is true when the value: is empty; starts with `$`, `{{`, or `[REDACTED:`; starts with `<` and ends with `>`; contains `(`; is one character repeated; or equals, without regard to letter case, one of `changeme`, `placeholder`, `example`, `none`, `null`, `nil`, `undefined`, `true`, `false`.
- `payment_card`: keeps the digits of the secret part. True when there are 13 to 19 digits, the first digit is 2 to 6, and `luhn` holds.
- `jwt_header`: the text before the first `.` of the secret part decodes with `decode_base64url` to a JSON object that has a string member `alg`.
- `high_entropy`: `entropy(secret part) >= 4.5`.
- `email_context` is false in two cases. First: the match is inside the authority of a URL. Look back from the match start to the previous whitespace or quote; the case holds when that stretch contains `://` and has none of `/`, `?`, `#` after it. Second: the match is followed by `:` and then a letter, a digit, `/`, `~`, or `.` (a remote of the form `git@host:path`).
- `phone_shape`: the secret part has 8 to 15 digits, and the character before it is not a letter or a digit.

- [ ] **Step 1: Write the failing tests** in `scanner/src/check.rs`.

```rust
#[test] fn luhn_accepts_valid_numbers() { assert!(luhn("4111111111111111")); assert!(luhn("378282246310005")); }
#[test] fn luhn_rejects_a_changed_digit() { assert!(!luhn("4111111111111112")); }
#[test] fn entropy_of_one_repeated_character_is_zero() { assert_eq!(entropy("aaaa"), 0.0); }
#[test] fn entropy_of_four_distinct_characters_is_two() { assert_eq!(entropy("abcd"), 2.0); }
#[test] fn entropy_splits_random_from_hex_and_paths() {
    assert!(entropy("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY") >= 4.5);
    assert!(entropy("da39a3ee5e6b4b0d3255bfef95601890afd80709") < 4.5);
    assert!(entropy("src/components/agents/RotateApiKeyDialog") < 4.5);
}
#[test] fn decodes_base64url() {
    assert_eq!(decode_base64url("eyJhbGciOiJIUzI1NiJ9").unwrap(), br#"{"alg":"HS256"}"#);
    assert_eq!(decode_base64url("-_8").unwrap(), [0xfb, 0xff]);
    assert!(decode_base64url("a b").is_none());
}
#[test] fn placeholders() {
    for value in ["", "${DB_PASSWORD}", "$TOKEN", "{{ secret }}", "<your-key>", "get_token()", "xxxx", "****",
                  "ChangeMe", "NULL", "[REDACTED:email]"] { assert!(is_placeholder(value), "{value}"); }
    for value in ["hunter2", "abc123def", "x1x2"] { assert!(!is_placeholder(value), "{value}"); }
}
// The context checks take the whole text. `range_of(text, part)` is a test helper that finds `part`.
#[test] fn card_needs_issuer_digit_and_luhn() {
    // "4111 1111 1111 1111" true; "1703318400000" false (first digit 1); "4111 1111 1111 1112" false
}
#[test] fn jwt_header_needs_alg() {
    // "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz" true
    // "eyJmb28iOiJiYXIifQ.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz" false ({"foo":"bar"} has no alg)
}
#[test] fn email_context_rejects_url_userinfo_and_git_remotes() {
    // "postgres://app:hunter2@db.example.com/x", match "hunter2@db.example.com": false
    // "git@github.com:org/repo.git", match "git@github.com": false
    // "https://example.com/?to=jane@example.com", match "jane@example.com": true
    // "mailto:jane@example.com" and "mail jane@example.com now": true
}
#[test] fn phone_shape_counts_digits_and_checks_the_left_side() {
    // "call +1 (415) 555-0132 now" true; "x+12345678901" false; "+1 23" false (3 digits)
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner check`. Expected: FAIL, functions not found.

- [ ] **Step 3: Implement** the functions in `scanner/src/check.rs`. `decode_base64url` is written by hand, with no new crate.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test -p scanner check`. Expected: PASS.

- [ ] **Step 5: Commit.** `git add scanner && git commit -m "feat(scanner): add the check functions"`

---

### Task 3: Config, errors, and the scan engine

**Files:**
- Create: `scanner/src/config.rs`, `scanner/src/error.rs`, `scanner/src/scanner.rs`, `scanner/src/builtin.rs`
- Modify: `scanner/src/lib.rs`

**Interfaces:**
- Consumes: `Check` from Task 2.
- Produces:

```rust
// config.rs. No `deny_unknown_fields` on ScanConfig: the command line reads it from a gateway.toml too.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ScanConfig { pub disable: Vec<String>, pub allow: Vec<String>, pub rules: Vec<CustomRule> }

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRule { pub id: String, pub group: Group, pub pattern: String }

// error.rs. Implements Display and std::error::Error. Every message names the rule id.
#[derive(Debug)]
pub enum Error {
    InvalidPattern { rule: String, source: regex::Error },
    InvalidRuleId { rule: String },     // the id does not match [a-z][a-z0-9_]*
    DuplicateRule { rule: String },     // a custom id equals a built-in id or another custom id
    UnknownRule { rule: String },       // `disable` names no built-in and no custom rule
}

// builtin.rs
pub(crate) struct RuleSpec { pub id: &'static str, pub group: Group, pub pattern: &'static str, pub check: Option<Check> }
pub(crate) const BUILTIN: &[RuleSpec] = &[];    // Tasks 4 and 5 fill it

// scanner.rs
pub struct Scanner { /* private */ }            // Send + Sync

pub struct Redacted<'t> { pub text: Cow<'t, str>, pub findings: Vec<Finding> }

impl Scanner {
    /// Compiles the built-in rules and the custom rules of `config` that belong to `groups`.
    pub fn new(config: &ScanConfig, groups: &[Group]) -> Result<Scanner, Error>;
    pub fn scan(&self, text: &str) -> Vec<Finding>;
    pub fn redact<'t>(&self, text: &'t str) -> Redacted<'t>;
    /// True when the scanner holds a rule of this group. Task 6 uses it.
    pub(crate) fn has_group(&self, group: Group) -> bool;
}
```

- `Scanner::new` validates the whole config, also the rules outside `groups`. Rule order is the built-in table, then the custom rules in config order.
- How `scan` works:
  1. A `RegexSet` holds the marker pattern `\[REDACTED:[a-z][a-z0-9_]*\]` and every active rule pattern. One `matches` call selects the rules to run. No match means no findings.
  2. For each selected rule, for each match: the span is the capture group named `secret` when the pattern has one, else the whole match.
  3. A candidate is dropped when its span is empty, when it overlaps an existing marker in the text, when its text is in `allow`, or when the rule's check returns false.
  4. Candidates are sorted by start. Spans that overlap merge into one finding over the union. Spans that only touch do not merge. The merged finding takes the rule with the lowest group, then the earliest rule order.
- `redact` returns `Cow::Borrowed` when there are no findings.

- [ ] **Step 1: Write the failing tests** in `scanner/src/scanner.rs`. The helper `scanner(rules: &[(&str, Group, &str)]) -> Scanner` builds custom rules for all groups.

```rust
#[test] fn finds_a_custom_rule() {
    let found = scanner(&[("emp", Group::Pii, r"EMP-\d{6}")]).scan("id EMP-123456 ok");
    assert_eq!(found, [Finding { rule: "emp".into(), group: Group::Pii, start: 3, end: 13 }]);
}
#[test] fn redacts_with_the_marker()     { /* same rule: "id EMP-123456 ok" gives "id [REDACTED:emp] ok" */ }
#[test] fn clean_text_is_borrowed()      { /* matches!(redact("nothing here").text, Cow::Borrowed(_)) */ }
#[test] fn secret_group_limits_the_span() { /* ("pw", Generic, r"pw=(?P<secret>\w+)"): "pw=abc;" gives "pw=[REDACTED:pw];" */ }
#[test] fn empty_secret_span_is_no_finding() { /* ("k", Generic, r"k=(?P<secret>\w*)"): "k=" gives no finding */ }
#[test] fn overlapping_findings_merge_under_the_higher_group() {
    // ("a", Pii, "abcd"), ("b", Secret, "cdef"): "xabcdefx" gives one finding, rule "b", start 1, end 7,
    // and redacts to "x[REDACTED:b]x"
}
#[test] fn same_group_overlap_takes_the_first_rule() { /* ("a", Pii, "abcd"), ("b", Pii, "cdef") gives rule "a" */ }
#[test] fn touching_findings_stay_apart() { /* ("a", Pii, "ab"), ("b", Pii, "cd"): "abcd" gives "[REDACTED:a][REDACTED:b]" */ }
#[test] fn allow_list_skips_exact_values() { /* allow ["EMP-000000"]: "EMP-000000 EMP-123456" gives one finding at 11 */ }
#[test] fn groups_select_rules()         { /* Scanner::new(config with the Pii rule, &[Group::Secret]) finds nothing */ }
#[test] fn disable_turns_a_rule_off()    { /* disable ["emp"] finds nothing */ }
#[test] fn marker_text_is_never_a_finding() {
    // ("r", Generic, "REDACTED") and ("e", Pii, "emp"): scan("[REDACTED:emp]") is empty,
    // and redact(redact(text)) equals redact(text) for "x REDACTED y EMP z emp"
}
#[test] fn keeps_character_boundaries() {
    // "é EMP-123456 日本" gives start 3, and redacts to "é [REDACTED:emp] 日本"
}
#[test] fn config_errors_name_the_rule() {
    // pattern "(" gives Error::InvalidPattern and a message that contains "emp"
    // id "Bad-Id" gives Error::InvalidRuleId; two rules "emp" give Error::DuplicateRule
    // disable ["nope"] gives Error::UnknownRule; a bad rule outside `groups` still fails
}
#[test] fn scanner_is_send_and_sync() { fn check<T: Send + Sync>() {} check::<Scanner>(); }
```

Also in `scanner/src/config.rs`:

```rust
#[test] fn reads_the_scan_table() {
    let config: ScanConfig = toml::from_str("disable = [\"email\"]\nallow = [\"x\"]\n[[rules]]\nid = \"emp\"\ngroup = \"pii\"\npattern = 'EMP-\\d{6}'\n[audit]\ngroups = []").unwrap();
    // disable, allow, and one rule are read; the unknown `audit` table is ignored
}
#[test] fn rejects_an_unknown_group() { /* group = "other" is an error */ }
#[test] fn rejects_an_unknown_rule_field() { /* `patern = "x"` in a rule is an error */ }
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner`. Expected: FAIL, `Scanner` not found.

- [ ] **Step 3: Implement** `ScanConfig`, `CustomRule`, `Error`, the empty `BUILTIN` table, and `Scanner`. Re-export the public types from `lib.rs`.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test -p scanner`. Expected: PASS.

- [ ] **Step 5: Commit.** `git add scanner && git commit -m "feat(scanner): add config, errors, and the scan engine"`

---

### Task 4: Built-in `secret` rules

**Files:**
- Modify: `scanner/src/builtin.rs`

**Interfaces:**
- Consumes: `RuleSpec`, `jwt_header`, `not_placeholder` from Tasks 2 and 3.
- Produces: the first 13 entries of `BUILTIN`, in this order, all in `Group::Secret`.

| id | pattern | check |
|---|---|---|
| `aws_access_key_id` | `\b(?:AKIA\|ASIA\|ABIA\|ACCA)[A-Z0-9]{16}\b` | none |
| `aws_secret_access_key` | `(?i)\baws[a-z0-9_.-]{0,20}secret[a-z0-9_.-]{0,20}["']?\s*[:=]\s*["']?(?P<secret>[A-Za-z0-9+/]{40})` | none |
| `github_token` | `\b(?:ghs_[A-Za-z0-9]+_eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\|(?:ghp\|gho\|ghu\|ghr\|ghs)_[A-Za-z0-9]{36,255})` | none |
| `github_fine_grained_token` | `\bgithub_pat_[A-Za-z0-9_]{36,255}` | none |
| `slack_token` | `\b(?:xox[abeoprs]\|xapp\|xwfp)[-.][A-Za-z0-9.-]{10,}` | none |
| `stripe_key` | `\b(?:(?:sk\|rk)_(?:org_)?(?:live\|test)_[A-Za-z0-9]{10,255}\|whsec_[A-Za-z0-9]{24,})` | none |
| `google_api_key` | `\bAIza[A-Za-z0-9_-]{35}` | none |
| `anthropic_api_key` | `\bsk-ant-[a-z0-9]+-[A-Za-z0-9_-]{32,}` | none |
| `openai_api_key` | `\bsk-(?:(?:proj\|svcacct\|admin\|service)-)?[A-Za-z0-9_-]{20,}T3BlbkFJ[A-Za-z0-9_-]{20,}` | none |
| `private_key` | `(?s)-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----.*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----\|-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----(?:[A-Za-z0-9+/=\s]\|\\[nr])+` | none |
| `jwt` | `\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}` | `jwt_header` |
| `url_credentials` | `(?i)\b[a-z][a-z0-9+.-]*://[^\s/:@]*:(?P<secret>[^\s/@]+)@` | `not_placeholder` |
| `authorization_header` | `(?i)\bauthorization["']?\s*[:=]\s*["']?(?:bearer\|basic\|token)\s+(?P<secret>[A-Za-z0-9._~+/=-]{8,})` | `not_placeholder` |

In the table `\|` stands for the regex `|`. Sources: prefixes come from the vendors' own docs (AWS IAM identifiers, GitHub token format updates, Slack token types, Stripe keys, Anthropic admin keys). Lengths and character sets of GitHub fine-grained, Stripe, Google, Anthropic, and OpenAI keys are not published; they follow the public gitleaks and trufflehog rules, loosened on length. A comment above the table says this.

- [ ] **Step 1: Write the failing tests** in `scanner/src/builtin.rs`. `secrets()` is `Scanner::new(&ScanConfig::default(), &[Group::Secret])`. `only(text)` returns the rule ids found. `redacted(text)` returns the redacted text.

```rust
#[test] fn aws_access_key_id() {
    assert_eq!(only("key AKIAIOSFODNN7EXAMPLE end"), ["aws_access_key_id"]);
    assert!(only("AKIAIOSFODNN7EXAMPL").is_empty());            // 19 characters
    assert!(only("XAKIAIOSFODNN7EXAMPLE").is_empty());           // no word boundary
}
#[test] fn aws_secret_access_key() {
    let text = "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    assert_eq!(redacted(text), "aws_secret_access_key = [REDACTED:aws_secret_access_key]");
    assert!(only("checksum = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY").is_empty());
}
#[test] fn github_tokens() {
    for prefix in ["ghp", "gho", "ghu", "ghr", "ghs"] { /* format!("{prefix}_{}", "A".repeat(36)) is github_token */ }
    // format!("ghs_{}_{}", "12345", <the JWT of the jwt test>) is one github_token finding over the whole value
    // format!("ghp_{}", "A".repeat(35)) is no finding
    // format!("github_pat_{}", "a1_".repeat(28)) is github_fine_grained_token
}
#[test] fn slack_tokens()   { /* format!("xoxb-{}-{}", "1234567890", "a".repeat(24)), format!("xoxe.xoxp-1-{}", "A".repeat(40)), format!("xapp-1-{}", "A".repeat(20)) match; "xoxb-short" does not */ }
#[test] fn stripe_keys()    { /* format!("sk_{}_{}", "live", "a1B2".repeat(6)), "rk_" + "test_" + 24, "sk_org_" + "live_" + 24, "whsec_" + 32 match; format!("sk_{}_{}", "live", "abc") does not */ }
#[test] fn google_api_key() { /* format!("AIza{}", "a-_1".repeat(8) + "abc") matches (35 after the prefix); 34 does not */ }
#[test] fn anthropic_api_key() { /* format!("sk-ant-{}-{}", "api03", "a".repeat(40)) matches; format!("sk-ant-{}", "short") does not */ }
#[test] fn openai_api_key() {
    // format!("sk-{}{}{}", "a".repeat(20), ["T3Blbk", "FJ"].concat(), "b".repeat(20)) matches
    // format!("sk-proj-{}{}{}", "a_-1".repeat(15), ["T3Blbk", "FJ"].concat(), "b".repeat(60)) matches
    // "sk-spinner-wave-container-large-enough" does not
}
#[test] fn private_key_blocks() {
    // A block with real line breaks, "-----BEGIN RSA PRIVATE KEY-----\nMIIE\nabcd\n-----END RSA PRIVATE KEY-----",
    // inside "a\n…\nb" redacts to "a\n[REDACTED:private_key]\nb".
    // The same block with the two characters `\` `n` in place of each line break redacts to one marker.
    // "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: x\n\nlQOY\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----" is one finding.
    // A block with no END line, "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n", is one finding.
    // A PUBLIC KEY block is no finding.
}
#[test] fn jwt() {
    // "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz" matches
    // "eyJmb28iOiJiYXIifQ.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz" does not (no alg)
    // two segments only: no finding
}
#[test] fn url_credentials() {
    assert_eq!(redacted("postgres://app:hunter2@db/x"), "postgres://app:[REDACTED:url_credentials]@db/x");
    assert_eq!(redacted("redis://:pw123456@cache:6379"), "redis://:[REDACTED:url_credentials]@cache:6379");
    // no finding: "https://example.com:8080/path@x", "https://user@host/x", "https://u:${PASSWORD}@host/"
}
#[test] fn authorization_header() {
    // "Authorization: Bearer abcdefgh12345678" redacts to "Authorization: Bearer [REDACTED:authorization_header]"
    // r#"{"authorization": "Basic dXNlcjpwYXNz"}"# has one finding
    // no finding: "Authorization required: Bearer tokens only", "authorization: bearer"
}
#[test] fn custom_rule_may_not_reuse_a_builtin_id() { /* id "jwt" gives Error::DuplicateRule */ }
#[test] fn a_builtin_rule_can_be_disabled() { /* disable ["jwt"]: the JWT above is no finding */ }
#[test] fn every_builtin_pattern_compiles_and_ids_are_unique() { /* Scanner::new(default, &Group::ALL) is Ok */ }
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner builtin`. Expected: FAIL, the rule tests find nothing.

- [ ] **Step 3: Implement** the 13 table entries.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test -p scanner`. Expected: PASS.

- [ ] **Step 5: Commit.** `git commit -am "feat(scanner): add the built-in secret rules"`

---

### Task 5: Built-in `generic` and `pii` rules

**Files:**
- Modify: `scanner/src/builtin.rs`

**Interfaces:**
- Consumes: `not_placeholder`, `high_entropy`, `email_context`, `phone_shape`, `payment_card`.
- Produces: five more `BUILTIN` entries after the `secret` rules, and one constant.

```rust
/// Names that mark a value as a secret. Task 6 uses it for JSON keys.
pub(crate) const SECRET_NAME: &str =
    r"password|passwd|secret[_-]?key|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credentials?";
```

| id | group | pattern | check |
|---|---|---|---|
| `generic_assignment` | generic | `(?i)\b[a-z0-9_.-]*(?:` + `SECRET_NAME` + `)["']?\s*[:=]\s*["']?(?P<secret>[^\s"',;]{6,})` | `not_placeholder` |
| `high_entropy_string` | generic | `[A-Za-z0-9+/_-]{32,}={0,2}` | `high_entropy` |
| `email` | pii | `\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b` | `email_context` |
| `phone_number` | pii | `\+[1-9][0-9]{0,3}(?:[ .-]?\(?[0-9]{1,4}\)?){1,5}` | `phone_shape` |
| `payment_card` | pii | `\b[0-9](?:[ -]?[0-9]){12,18}\b` | `payment_card` |

`RuleSpec.pattern` is a `&'static str`, so the `generic_assignment` pattern is built with `concat!` from a macro that holds the name list, or the field type changes to `String`. The builder picks one.

- [ ] **Step 1: Write the failing tests** in `scanner/src/builtin.rs`. `all()` scans with `Group::ALL`.

```rust
#[test] fn generic_assignment() {
    assert_eq!(redacted_all("DB_PASSWORD=hunter2"), "DB_PASSWORD=[REDACTED:generic_assignment]");
    assert_eq!(redacted_all(r#""api_key": "abc123def""#), r#""api_key": "[REDACTED:generic_assignment]""#);
    for clean in ["max_tokens: 4096", "tokenizer = gpt2-large", "secret_name: prod-db", "password = ${DB_PASSWORD}",
                  "token = get_token()", "PWD=/home/user/project", "the password: it is long", "password: abc"] {
        assert!(only_all(clean).is_empty(), "{clean}");
    }
}
#[test] fn high_entropy_string() {
    assert_eq!(only_all("key wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY end"), ["high_entropy_string"]);
    assert!(only_all("da39a3ee5e6b4b0d3255bfef95601890afd80709").is_empty());
    assert!(only_all("src/components/agents/RotateApiKeyDialog.tsx").is_empty());
}
#[test] fn email() {
    assert_eq!(redacted_all("mail jane.doe+x@example.co.uk now"), "mail [REDACTED:email] now");
    assert!(only_all("user@localhost").is_empty());
    assert!(only_all("git@github.com:org/repo.git").is_empty());
}
#[test] fn url_password_keeps_its_host() {
    assert_eq!(redacted_all("postgres://app:hunter2@db.example.com/x"),
               "postgres://app:[REDACTED:url_credentials]@db.example.com/x");
}
#[test] fn phone_number() {
    assert_eq!(redacted_all("call +1 (415) 555-0132 now"), "call [REDACTED:phone_number] now");
    for clean in ["UTC+0530", "2+2=4", "x+12345678901", "+1"] { assert!(only_all(clean).is_empty(), "{clean}"); }
}
#[test] fn payment_card() {
    assert_eq!(redacted_all("card 4111 1111 1111 1111 ok"), "card [REDACTED:payment_card] ok");
    assert_eq!(only_all("4111-1111-1111-1111"), ["payment_card"]);
    for clean in ["1703318400000", "4111 1111 1111 1112", "id 12345678901234567890123"] { assert!(only_all(clean).is_empty(), "{clean}"); }
}
#[test] fn a_token_in_an_assignment_takes_the_secret_rule() {
    // format!("GITHUB_TOKEN={}", <ghp token>) gives one finding with rule github_token
}
#[test] fn secret_group_alone_ignores_generic_and_pii() {
    // secrets().scan("DB_PASSWORD=hunter2 jane@example.com 4111 1111 1111 1111") is empty
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner builtin`. Expected: FAIL on the new tests.

- [ ] **Step 3: Implement** `SECRET_NAME` and the five entries.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test -p scanner`. Expected: PASS.

- [ ] **Step 5: Commit.** `git commit -am "feat(scanner): add the generic and PII rules"`

---

### Task 6: JSON redaction

**Files:**
- Create: `scanner/src/json.rs`
- Modify: `scanner/src/lib.rs`

**Interfaces:**
- Consumes: `Scanner::scan`, `Scanner::has_group`, `SECRET_NAME`, `is_placeholder`.
- Produces:

```rust
/// One finding inside a JSON value. `path` is a dot path like `content.0.text`; the root is "".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonFinding { pub path: String, pub rule: String, pub group: Group }

impl Scanner {
    /// Redacts every string value in place and returns the findings in walk order.
    /// `skip` holds dot paths; `*` stands for any array index. A skipped value and
    /// everything under it stay untouched.
    pub fn redact_json(&self, value: &mut serde_json::Value, skip: &[&str]) -> Vec<JsonFinding>;
}
```

- The walk visits object members in map order and array items by index. Keys are never scanned and never changed. Numbers, booleans, and null are never scanned.
- A string value gets `redact`. Each text finding gives one `JsonFinding` with the path of the string.
- Key-name rule, id `generic_key_name`, group `Generic`: it applies to a string value that sits directly under an object key, when the lowercased key ends with one of the `SECRET_NAME` alternatives or equals `authorization`, the scanner holds the `Generic` group, the id is not disabled, and the value is not a placeholder and not in `allow`. The whole string becomes one marker and one finding. When the text rules also find something inside the string, the marker takes the best of those rules (lowest group, then first in text); otherwise it takes `generic_key_name`.
- `generic_key_name` is a valid id for `disable`, and a custom rule may not use it.

- [ ] **Step 1: Write the failing tests** in `scanner/src/json.rs`. `token()` is `format!("ghp_{}", "A".repeat(36))`. `all()` and `secrets()` are scanners with a custom rule `("emp", Pii, r"EMP-\d{6}")`.

```rust
#[test] fn redacts_strings_at_any_depth() {
    let mut value = json!({"user": "bob", "note": "id EMP-123456", "list": ["EMP-000001", 7, null], "n": 123456});
    let mut found = all().redact_json(&mut value, &[]);
    found.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(value, json!({"user": "bob", "note": "id [REDACTED:emp]", "list": ["[REDACTED:emp]", 7, null], "n": 123456}));
    assert_eq!(found.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["list.0", "note"]);
}
#[test] fn root_string_has_an_empty_path() { /* json!("EMP-123456") gives path "" and value "[REDACTED:emp]" */ }
#[test] fn keys_are_never_changed() { /* json!({"EMP-123456": "x"}) is unchanged, no findings */ }
#[test] fn one_string_can_hold_several_findings() { /* "EMP-000001 EMP-000002" gives two findings with the same path */ }
#[test] fn key_name_rule_redacts_the_whole_value() {
    let mut value = json!({"db": {"password": "hunter2", "port": 5432}, "token": "", "api_key": "${KEY}",
                           "max_tokens": "4096", "Authorization": "abc", "passwords": ["hunter2"]});
    // db.password becomes "[REDACTED:generic_key_name]", Authorization becomes "[REDACTED:generic_key_name]";
    // token, api_key, max_tokens, port, and the array under passwords are unchanged. Two findings.
}
#[test] fn key_name_marker_takes_an_inner_secret_rule() { /* {"token": token()} gives "[REDACTED:github_token]", one finding */ }
#[test] fn key_name_rule_needs_the_generic_group() { /* secrets(): {"password": "hunter2"} is unchanged */ }
#[test] fn key_name_rule_can_be_disabled() { /* disable ["generic_key_name"]: {"password": "hunter2"} is unchanged */ }
#[test] fn skip_paths_protect_exact_positions() {
    let mut value = json!({"content": [
        {"type": "image", "data": token()}, {"type": "text", "text": token()},
        {"type": "resource", "resource": {"blob": token(), "text": token()}}],
        "structuredContent": {"data": token()}});
    let found = secrets().redact_json(&mut value, &["content.*.data", "content.*.resource.blob"]);
    // content.0.data and content.2.resource.blob still hold the token.
    // content.1.text, content.2.resource.text, and structuredContent.data hold the marker. Three findings.
}
#[test] fn star_matches_array_indexes_only() { /* {"content": {"x": {"data": token()}}} with the same skips is redacted */ }
#[test] fn shape_and_types_survive() {
    // A value with nested objects, arrays, numbers (1, 1.5, 1e3), booleans, null, and tokens in strings:
    // after redact_json, a `shape` helper that maps every string to "" gives the same result as before.
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner json`. Expected: FAIL, `redact_json` not found.

- [ ] **Step 3: Implement** `redact_json` and the key-name rule in `scanner/src/json.rs`.

- [ ] **Step 4: Run to verify it passes, with and without the gateway's `serde_json` features.**

Run: `cargo test -p scanner` and then `cargo test --workspace`
Expected: PASS both times.

- [ ] **Step 5: Commit.** `git add scanner && git commit -m "feat(scanner): redact JSON values"`

---

### Task 7: Command line

**Files:**
- Create: `scanner/src/main.rs`, `scanner/tests/cli.rs`

**Interfaces:**
- Consumes: `Scanner`, `ScanConfig`, `Group`, `redact_json`.
- Produces: the binary `scanner`.

```
scanner scan   [--config FILE] [--groups LIST] [--json] [--format text|json] [FILE]...
scanner redact [--config FILE] [--groups LIST] [--json] [FILE]
```

- `--groups` is a comma-separated list of `secret`, `generic`, `pii`. Default: `secret`.
- `--config FILE` reads a TOML file and uses its `[scan]` table as `ScanConfig`. Other tables and other keys are ignored, so a `gateway.toml` works.
- `scan`, text input: one line per finding, `{file}:{line}:{column}: {rule}`. Line and column start at 1. The column counts characters. A finding over several lines reports its start. Stdin shows as `<stdin>`.
- `scan --json`: each input is one JSON document. One line per finding, `{file}:{path}: {rule}`. The root path shows as `$`.
- `scan --format json`: one JSON object per line with `file`, `rule`, `group`, and either `line` and `column` or `path`.
- `redact` writes the redacted input to stdout. With `--json` it writes the redacted document as compact JSON and a line break.
- Exit codes: 0 clean, 1 findings (`scan` only), 2 error. Errors go to stderr as `scanner: {message}`. A file that cannot be read, invalid JSON under `--json`, and an invalid config are errors.
- Output never holds a matched value.

- [ ] **Step 1: Write the failing tests** in `scanner/tests/cli.rs`. `run(args, stdin) -> (code, stdout, stderr)` starts `env!("CARGO_BIN_EXE_scanner")`. Files live in a `tempfile::tempdir()`. `token()` is as in Task 6.

```rust
#[test] fn clean_file_exits_zero() { /* "nothing here\n": code 0, empty stdout */ }
#[test] fn reports_file_line_column_and_rule() {
    // File "line one\nkey = <token>\n": stdout is "{path}:2:7: github_token\n", code 1, and stdout does not contain the token.
}
#[test] fn column_counts_characters() { /* "é <token>": "{path}:1:3: github_token" */ }
#[test] fn reads_stdin_without_a_file() { /* stdin "<token>": "<stdin>:1:1: github_token", code 1 */ }
#[test] fn scans_every_named_file() { /* clean a.txt, token in b.txt: code 1, one line, it names b.txt */ }
#[test] fn default_group_is_secret() {
    // File "jane@example.com DB_PASSWORD=hunter2": code 0.
    // With --groups secret,generic,pii: code 1, lines with generic_assignment and email.
}
#[test] fn format_json_prints_one_object_per_finding() { /* the line parses to {"file", "line": 2, "column": 7, "rule": "github_token", "group": "secret"} */ }
#[test] fn json_input_reports_paths() {
    // File {"a": {"b": "<token>"}} with --json: "{path}:a.b: github_token". A root string reports "$".
}
#[test] fn redact_writes_the_redacted_text() { /* stdin "x <token> y": stdout "x [REDACTED:github_token] y", code 0 */ }
#[test] fn redact_json_writes_valid_json() { /* stdin {"k": "<token>", "n": 1}: stdout parses to {"k": "[REDACTED:github_token]", "n": 1} */ }
#[test] fn config_adds_custom_rules_from_a_gateway_file() {
    // Config: "[policy]\ndefault = \"allow\"\n[scan]\n[scan.audit]\ngroups = []\n[[scan.rules]]\nid = \"emp\"\ngroup = \"secret\"\npattern = 'EMP-\\d{6}'"
    // stdin "EMP-123456": "<stdin>:1:1: emp", code 1.
}
#[test] fn errors_exit_two() {
    // a missing file: code 2, stderr names the file
    // --json with input "{": code 2
    // a config with disable = ["nope"]: code 2, stderr contains "nope"
    // --groups other: code 2
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p scanner --test cli`. Expected: FAIL, the binary does not exist or prints nothing.

- [ ] **Step 3: Implement** `scanner/src/main.rs` with `clap` derive.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test -p scanner`. Expected: PASS.

- [ ] **Step 5: Commit.** `git add scanner && git commit -m "feat(scanner): add the scan and redact commands"`

---

### Task 8: Properties, benchmark, README

**Files:**
- Create: `scanner/tests/properties.rs`, `scanner/benches/scan.rs`, `scanner/README.md`
- Modify: `scanner/Cargo.toml` (`[[bench]] name = "scan"`, `harness = false`), `README.md` (root)

**Interfaces:**
- Consumes: the public API.
- Produces: no new API.

- [ ] **Step 1: Write the property tests** in `scanner/tests/properties.rs`. `corpus()` builds one text at run time: prose, a `.env` block, a JSON snippet, a URL with a password, a private key block, a JWT, an email, a phone number, a card number, and one token per `secret` rule, with non-ASCII words between them.

```rust
#[test] fn every_builtin_rule_fires_on_the_corpus() { /* the set of rule ids found equals the set of BUILTIN ids, without generic_key_name */ }
#[test] fn redaction_is_idempotent() { /* redact(redact(corpus)) == redact(corpus) */ }
#[test] fn redacted_text_has_no_findings() { /* scan(redact(corpus).text) is empty */ }
#[test] fn findings_are_ordered_and_apart() { /* each start >= the previous end; each range is on a char boundary */ }
#[test] fn no_planted_value_survives() { /* the redacted corpus contains none of the planted values */ }
#[test] fn findings_hold_no_value() { /* format!("{:?}", findings) contains none of the planted values */ }
```

The first test uses a new `pub fn rule_ids() -> Vec<&'static str>` in `scanner/src/lib.rs`. It returns every built-in id in table order, then `generic_key_name`. The corpus is plain text, so the test expects every id except `generic_key_name`.

- [ ] **Step 2: Run the properties.** Run: `cargo test -p scanner --test properties`. Expected: FAIL first on `rule_ids` not found; after adding `rule_ids`, PASS. A property that fails names a defect in Tasks 3 to 6: fix it there, with a unit test that reproduces it.

- [ ] **Step 3: Write the benchmark** in `scanner/benches/scan.rs`: two inputs of 1 MB built at run time, `clean` (source-like text with no findings) and `dirty` (the same with one planted token every 4 KB). Four benches: `scan` on each input with `Group::ALL`, and with `[Group::Secret]`.

- [ ] **Step 4: Run the benchmark.**

Run: `cargo bench -p scanner`
Expected: four results. Gate from the spec: `clean` with `Group::ALL` takes at most 100 ms per 1 MB. When it takes longer, stop and rule on the rule selection before Task 9.

- [ ] **Step 5: Write `scanner/README.md`:** what it does, the rule table by group (ids from `rule_ids`), the config tables, the command-line usage with the pre-commit use, the limits from the spec's Non-goals, and the benchmark numbers with the machine they came from. Add `scanner/` to the Project Structure and a short section to the root `README.md`.

- [ ] **Step 6: Commit.** `git add -A && git commit -m "test(scanner): add corpus properties, a benchmark, and the README"`

---

### Task 9: Gateway config and the `scan` module

**Files:**
- Create: `gateway/src/scan.rs`
- Modify: `gateway/Cargo.toml` (`scanner = { path = "../scanner" }`), `gateway/src/lib.rs`, `gateway/src/config.rs`, `gateway/src/audit.rs`

**Interfaces:**
- Consumes: `scanner::{Scanner, ScanConfig, CustomRule, Group, JsonFinding}`.
- Produces:

```rust
// config.rs. Config gains `pub scan: ScanSection`. All four structs: #[serde(default, deny_unknown_fields)].
pub struct ScanSection { pub disable: Vec<String>, pub allow: Vec<String>, pub rules: Vec<CustomRule>,
                         pub audit: ScanAudit, pub results: ScanResults, pub arguments: ScanArguments }
pub struct ScanAudit     { pub groups: Vec<Group> }                           // default: secret, generic, pii
pub struct ScanResults   { pub action: ScanAction, pub groups: Vec<Group> }   // default: Redact, [secret]
pub struct ScanArguments { pub action: ScanAction, pub groups: Vec<Group> }   // default: Off, [secret]
#[serde(rename_all = "lowercase")] pub enum ScanAction { Off, Redact, Block }

// audit.rs
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FindingSummary { #[serde(rename = "where")] pub place: Place, pub rule: String, pub count: u32 }
#[derive(Debug, Clone, Copy, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
pub enum Place { Arguments, Result }

// scan.rs
pub const RESULT_SKIP: [&str; 2] = ["content.*.data", "content.*.resource.blob"];

pub enum ArgumentCheck { Pass, Redacted, Blocked(String) }      // Blocked holds the reason
pub enum ResultCheck { Clean, Redacted(Vec<FindingSummary>), Blocked(Vec<FindingSummary>) }

pub struct Scanners { /* audit: Option<Scanner>, arguments and results: Option<(Scanner, ScanAction)> */ }

impl Scanners {
    /// A target with action `off` or with no groups gets no scanner.
    pub fn from_config(config: &ScanSection) -> anyhow::Result<Scanners>;
    /// The arguments as they may appear in the audit log, and what the audit scanner found in them.
    pub fn for_audit(&self, arguments: &Value) -> (Value, Vec<FindingSummary>);
    /// A `detail` text as it may appear in the audit log.
    pub fn audit_text(&self, text: &str) -> String;
    /// Applies the arguments target. `Redacted` means `arguments` was changed in place.
    pub fn check_arguments(&self, tool: &str, arguments: &mut Value) -> ArgumentCheck;
    /// Applies the results target to the `result` member of a response. `Redacted` means it was changed in place.
    pub fn check_result(&self, result: &mut Value) -> ResultCheck;
}

/// The reason text of a blocked result, for example "the tool result holds sensitive data (rules: github_token, jwt)".
pub fn result_block_reason(findings: &[FindingSummary]) -> String;
```

- Summaries hold one entry per rule, sorted by rule id, with the number of findings as `count`.
- `Blocked` reason for arguments names the first finding: `argument "{path}" of tool "{tool}" holds sensitive data (rule {rule})`.
- `check_result` uses `RESULT_SKIP`. `for_audit` and `check_arguments` use no skip paths.
- With no audit scanner, `for_audit` returns a copy of the arguments and no findings, and `audit_text` returns the text unchanged.

- [ ] **Step 1: Write the failing tests.** In `gateway/src/config.rs`:

```rust
#[test] fn scan_defaults() {
    let scan = Config::from_toml("").unwrap().scan;
    assert_eq!(scan.audit.groups, [Group::Secret, Group::Generic, Group::Pii]);
    assert_eq!((scan.results.action, scan.results.groups.as_slice()), (ScanAction::Redact, [Group::Secret].as_slice()));
    assert_eq!((scan.arguments.action, scan.arguments.groups.as_slice()), (ScanAction::Off, [Group::Secret].as_slice()));
}
#[test] fn scan_section_reads_every_key() { /* disable, allow, one [[scan.rules]], [scan.audit] groups = [], [scan.results] action = "block", [scan.arguments] action = "redact" groups = ["secret", "pii"] */ }
#[test] fn a_partial_target_keeps_its_other_default() { /* "[scan.results]\ngroups = [\"pii\"]" keeps action Redact */ }
#[test] fn scan_section_rejects_unknown_keys_and_values() { /* "[scan]\ndisabel = []", action = "drop", groups = ["other"] are errors */ }
```

In `gateway/src/scan.rs`, with `scanners(toml)` built from `Config::from_toml(toml).unwrap().scan` and `token()` as before:

```rust
#[test] fn audit_redacts_all_groups_by_default() {
    let (logged, found) = scanners("").for_audit(&json!({"text": token(), "to": "jane@example.com", "n": 5}));
    assert_eq!(logged, json!({"text": "[REDACTED:github_token]", "to": "[REDACTED:email]", "n": 5}));
    // found: [{Arguments, "email", 1}, {Arguments, "github_token", 1}], sorted by rule
}
#[test] fn audit_counts_per_rule() { /* two tokens in two strings give one summary with count 2 */ }
#[test] fn audit_off_with_empty_groups() { /* "[scan.audit]\ngroups = []": arguments unchanged, no findings; audit_text unchanged */ }
#[test] fn audit_text_redacts() { /* format!("boom {}", token()) gives "boom [REDACTED:github_token]" */ }
#[test] fn arguments_pass_by_default() { /* check_arguments is Pass and the value is unchanged */ }
#[test] fn arguments_redact_in_place() { /* action = "redact": Redacted, value {"text": "[REDACTED:github_token]"} */ }
#[test] fn arguments_block_names_tool_path_and_rule() {
    // action = "block", arguments {"options": {"text": token()}}:
    // Blocked("argument \"options.text\" of tool \"echo\" holds sensitive data (rule github_token)")
}
#[test] fn arguments_target_uses_its_own_groups() { /* action = "block", default groups: {"to": "jane@example.com"} is Pass */ }
#[test] fn results_redact_by_default() { /* {"content": [{"type": "text", "text": token()}]}: Redacted([{Result, "github_token", 1}]), text is the marker */ }
#[test] fn results_clean_is_clean() { /* {"content": [{"type": "text", "text": "hi"}]}: Clean */ }
#[test] fn results_skip_base64_payloads_only() {
    // {"content": [{"type": "image", "data": token()}]}: Clean, unchanged
    // {"structuredContent": {"data": token()}}: Redacted
}
#[test] fn results_block() { /* action = "block": Blocked([..]); result_block_reason gives "the tool result holds sensitive data (rules: github_token)" */ }
#[test] fn results_ignore_generic_and_pii_by_default() { /* text "DB_PASSWORD=hunter2 jane@example.com": Clean */ }
#[test] fn bad_scan_config_fails_with_the_rule_name() { /* disable = ["nope"]: from_config is Err, message contains "nope" */ }
#[test] fn custom_rule_and_allow_reach_every_target() { /* an "emp" secret rule redacts in audit and results; an allowed token is not a finding */ }
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p mcp-gateway --lib scan`. Expected: FAIL, types not found.

- [ ] **Step 3: Implement** the config structs, `FindingSummary`, `Place`, and `gateway/src/scan.rs`.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test --workspace`. Expected: PASS.

- [ ] **Step 5: Commit.** `git add -A && git commit -m "feat(gateway): add the scan config and the scan targets"`

---

### Task 10: Audit redaction and `findings`

**Files:**
- Modify: `gateway/src/audit.rs`, `gateway/src/proxy.rs`, `gateway/tests/gateway.rs`, `gateway/README.md`

**Interfaces:**
- Consumes: `Scanners`, `FindingSummary` from Task 9.
- Produces:
  - `AuditRecord` gains `pub findings: Vec<FindingSummary>` after `detail`, with `#[serde(skip_serializing_if = "Vec::is_empty")]`.
  - `Core` gains a `scanners: Scanners` field, built in `Core::new`. A bad `[scan]` section makes `Core::new` fail.
  - Every `AuditRecord` in `proxy.rs` is built by one private helper, so no record can skip the audit scanner:

```rust
/// `arguments` are the client's own. The helper runs the audit scanner on them, then applies `log_arguments`.
fn audit_record(&self, tool: String, arguments: Option<&Value>, outcome: Outcome, duration_ms: u64,
                attempts: u32, detail: Option<String>, result_findings: Vec<FindingSummary>) -> AuditRecord;
```

- The record's `arguments` are the redacted copy. `findings` holds the argument findings first, then `result_findings`. `detail` passes through `audit_text`. With `log_arguments = false` the arguments are left out and the findings stay.

- [ ] **Step 1: Write the failing tests.** In `gateway/src/audit.rs`:

```rust
#[test] fn record_without_findings_has_no_findings_key() { /* serialize: no "findings" member */ }
#[test] fn findings_serialize_with_where() { /* [{"where": "arguments", "rule": "email", "count": 2}] */ }
```

In `gateway/src/proxy.rs`, using the existing helpers `core_with`, `call_line`, `text_result_line`, `audits`:

```rust
#[test] fn audit_hides_a_secret_in_arguments() {
    // Default config. Call echo with {"text": token()}, then the server answers "ok".
    // The record has arguments {"text": "[REDACTED:github_token]"} and a finding {arguments, github_token, 1}.
    // The line sent to the server still holds the token.
}
#[test] fn audit_hides_personal_data_by_default() { /* {"to": "jane@example.com"} is logged as {"to": "[REDACTED:email]"} */ }
#[test] fn findings_stay_when_arguments_are_not_logged() { /* log_arguments = false: no arguments, one finding */ }
#[test] fn empty_audit_groups_log_arguments_as_sent() { /* "[scan.audit]\ngroups = []": arguments hold the token, no findings */ }
#[test] fn denied_record_has_findings() { /* policy deny = ["echo"]: outcome denied, arguments redacted, one finding */ }
#[test] fn dropped_call_record_is_redacted() { /* a tools/call without id: outcome dropped_no_id, arguments redacted, one finding */ }
#[test] fn cache_hit_record_is_redacted() { /* second call of a cached tool: outcome cache_hit, arguments redacted */ }
#[test] fn detail_is_redacted_but_the_client_gets_the_server_line() {
    // The server answers with a JSON-RPC error whose message is format!("boom {}", token()).
    // The client gets the server's line unchanged. The record's detail is "boom [REDACTED:github_token]".
}
#[test] fn new_fails_on_a_bad_scan_section() { /* "[scan]\ndisable = [\"nope\"]": Core::new is Err, message contains "nope" */ }
```

In `gateway/tests/gateway.rs`:

```rust
#[tokio::test] async fn audit_file_never_holds_a_secret_from_arguments() {
    // Config "[scan.results]\naction = \"off\"". Call echo with {"text": token()}. The reply text is the token.
    // After finish: the record's arguments.text is the marker, findings has one entry,
    // and the raw text of the audit file does not contain the token.
}
```

`Finished` has no raw audit text today. Add `pub audit_text: String` to it in `gateway/tests/common/mod.rs`.

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p mcp-gateway`. Expected: FAIL to compile on `findings`, then the new tests fail.

- [ ] **Step 3: Implement.** Add the field, the helper, and `scanners`. Replace every `AuditRecord { .. }` literal in `proxy.rs` production code with the helper. Tests that build an `AuditRecord` literal add `findings: Vec::new()`.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test --workspace`. Expected: PASS, with all earlier gateway tests green.

- [ ] **Step 5: Update `gateway/README.md`:** the audit section shows a record with redacted arguments and `findings`, and states that `log_arguments = false` keeps the findings.

- [ ] **Step 6: Commit.** `git add -A && git commit -m "feat(gateway): redact the audit log and report findings"`

---

### Task 11: The arguments target

**Files:**
- Modify: `gateway/src/proxy.rs`, `gateway/tests/gateway.rs`, `gateway/README.md`

**Interfaces:**
- Consumes: `Scanners::check_arguments`.
- Produces: in `start_call`, after the policy check passes and before the cache lookup:
  - `Blocked(reason)`: reply `tool_error_reply(id, "Blocked by gateway scan: {reason}")`, audit outcome `Denied`, `attempts` 0, `duration_ms` 0, `detail` the reason. Nothing goes to the server.
  - `Redacted`: the redacted arguments replace `params.arguments` in the message that goes to the server and in the stored retry request. The cache key uses the redacted arguments. `Call.arguments` keeps the client's own arguments, because the audit scanner reads those.
  - `Pass`: as today.

- [ ] **Step 1: Write the failing tests** in `gateway/src/proxy.rs`.

```rust
#[test] fn arguments_pass_to_the_server_by_default() { /* the ToServer line holds the token */ }
#[test] fn redact_sends_the_marker_to_the_server() {
    // "[scan.arguments]\naction = \"redact\"": to_server_json(..)["params"]["arguments"]["text"] is the marker,
    // and every other member of the request is as the client sent it.
}
#[test] fn redacted_arguments_share_a_cache_entry() {
    // action redact, echo with cache_ttl_ms: two calls with two different tokens. The second is a cache hit.
}
#[test] fn a_retry_resends_the_redacted_arguments() { /* action redact, tool with retry: the second ToServer line holds the marker, not the token */ }
#[test] fn block_answers_with_a_tool_error() {
    // "[scan.arguments]\naction = \"block\"": the reply has isError true and the text
    // "Blocked by gateway scan: argument \"text\" of tool \"echo\" holds sensitive data (rule github_token)".
    // Nothing goes to the server. The record: outcome denied, attempts 0, detail is the reason, one finding.
}
#[test] fn block_leaves_nothing_pending() { /* after a block, ServerClosed produces no reply for that id */ }
#[test] fn policy_runs_before_the_scan() { /* deny = ["echo"] and action block: the reason is the deny list */ }
#[test] fn block_ignores_groups_it_does_not_hold() { /* action block, default groups: {"to": "jane@example.com"} reaches the server */ }
```

In `gateway/tests/gateway.rs`:

```rust
#[tokio::test] async fn blocks_a_call_with_a_secret_in_its_arguments() {
    // Config action block. Call echo with the token: the reply has isError true and names the rule.
    // Then call echo with {"text": "hi"}: the reply is "hi". Audit outcomes: ["denied", "ok"].
}
#[tokio::test] async fn sends_redacted_arguments_to_the_server() {
    // Config "[scan.arguments]\naction = \"redact\"\n[scan.results]\naction = \"off\"".
    // Call echo with the token: the server echoes what it received, so the reply text is the marker.
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p mcp-gateway`. Expected: FAIL on the new tests.

- [ ] **Step 3: Implement** the three branches in `start_call`.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test --workspace`. Expected: PASS.

- [ ] **Step 5: Update `gateway/README.md`:** `[scan.arguments]` in the config reference, with the three actions and why the default is `off`.

- [ ] **Step 6: Commit.** `git commit -am "feat(gateway): scan tool arguments"`

---

### Task 12: The results target

**Files:**
- Modify: `gateway/src/audit.rs` (`Outcome::ResultBlocked`), `gateway/src/proxy.rs`, `gateway/src/bin/fake_mcp_server.rs`, `gateway/tests/gateway.rs`, `gateway/tests/fake_server.rs`, `gateway/README.md`, `README.md` (root)

**Interfaces:**
- Consumes: `Scanners::check_result`, `result_block_reason`, `audit_record` with `result_findings`.
- Produces:
  - `Outcome::ResultBlocked`, serialized as `result_blocked`.
  - A new fake-server tool `raw`: it answers with `arguments.result` as the whole result object. `TOOLS` grows to 10 entries. Tests that count the listed tools change with it.
  - In `on_server_message`, for the final answer of a tracked call that has a `result` member, also when `isError` is true:
    - `Clean`: as today. The client gets the server's bytes, or `with_id` after a retry.
    - `Redacted(findings)`: the client gets the gateway's serialization of the response with the redacted result, under the client's id. A successful result goes to the cache in its redacted form. The outcome stays `Ok` or `ToolError`. The record holds the findings.
    - `Blocked(findings)`: the client gets `tool_error_reply(client_id, "Blocked by gateway scan: {reason}")` with `result_block_reason`. Nothing is cached. Outcome `ResultBlocked`, `detail` the reason, and the record holds the findings.
  - A JSON-RPC error response is not scanned. A retry decision is made before the scan, as today.

- [ ] **Step 1: Write the failing tests** in `gateway/src/proxy.rs`.

```rust
#[test] fn clean_result_reaches_the_client_byte_for_byte() { /* default config: ToClient equals the server's line */ }
#[test] fn result_with_a_secret_gets_the_marker() {
    // The server answers with text token(). The client's result.content[0].text is "[REDACTED:github_token]",
    // the id is the client's, outcome ok, findings [{result, github_token, 1}].
}
#[test] fn tool_error_result_is_redacted_too() { /* isError true with a token: marker, isError still true, outcome tool_error */ }
#[test] fn redaction_keeps_numbers_digit_for_digit() {
    // Server line with "structuredContent": {"n": 1.50, "big": 12345678901234567890, "k": "<token>"}:
    // the ToClient text contains "1.50" and "12345678901234567890".
}
#[test] fn secret_inside_serialized_json_text_is_redacted() {
    // The text item holds serde_json::to_string(&json!({"key": token()})). The client's text has the marker and no token.
}
#[test] fn base64_payloads_pass_untouched() {
    // {"content": [{"type": "image", "data": token(), "mimeType": "image/png"}]}: ToClient equals the server's line.
}
#[test] fn structured_content_data_is_scanned() { /* {"structuredContent": {"data": token()}} gets the marker */ }
#[test] fn block_replaces_the_result() {
    // "[scan.results]\naction = \"block\"": isError true, text
    // "Blocked by gateway scan: the tool result holds sensitive data (rules: github_token)".
    // Outcome result_blocked, detail is the reason, findings hold the rule.
}
#[test] fn blocked_result_is_not_cached() { /* cached tool, action block: the second call goes to the server */ }
#[test] fn cache_serves_the_redacted_result() {
    // Cached tool, default config. The second call is a cache hit, its text is the marker,
    // and its record has no result findings.
}
#[test] fn redacted_answer_to_a_retry_carries_the_client_id() { /* first attempt fails, second returns a token: id is the client's, text is the marker */ }
#[test] fn results_off_forwards_the_server_line() { /* "[scan.results]\naction = \"off\"": ToClient equals the server's line */ }
#[test] fn rpc_error_is_not_scanned() { /* a JSON-RPC error with a token in its message reaches the client unchanged */ }
#[test] fn untracked_responses_are_not_scanned() { /* a resources/read result with a token reaches the client unchanged */ }
```

In `gateway/tests/fake_server.rs`: `raw` returns its `result` argument, and `tools/list` names 10 tools.

In `gateway/tests/gateway.rs`:

```rust
#[tokio::test] async fn replaces_a_secret_in_a_tool_result() {
    // Default config. echo with the token: the reply text is the marker. Audit: outcome ok,
    // findings for arguments and for result, and the audit file text has no token.
}
#[tokio::test] async fn blocks_a_tool_result_when_configured() { /* action block: isError true, outcome result_blocked */ }
#[tokio::test] async fn leaves_image_data_alone() { /* raw with an image item whose data is the token: the reply's data equals the token */ }
#[tokio::test] async fn redacts_a_large_result_in_time() {
    // echo with 2.5 MB of "x ", then the token, then 2.5 MB of "x ". The reply arrives within 10 s,
    // its text has the same length minus the token plus the marker, and it holds the marker.
}
```

- [ ] **Step 2: Run to verify it fails.** Run: `cargo test -p mcp-gateway`. Expected: FAIL on the new tests.

- [ ] **Step 3: Implement** `Outcome::ResultBlocked`, the `raw` tool, and the result branch in `on_server_message`.

- [ ] **Step 4: Run to verify it passes.** Run: `cargo test --workspace`. Expected: PASS, the existing 5 MB test included.

- [ ] **Step 5: Update the docs.** `gateway/README.md`: a "Scanning" section (what is scanned, the three targets and their defaults, the marker, the write-back cost, the known gaps from the spec), `[scan]` in the config reference, `result_blocked` in the outcome table, `src/scan.rs` in the code map. Root `README.md`: the gateway section names scanning.

- [ ] **Step 6: Run the full gate.**

Run: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
Expected: no output from fmt, no warnings, all tests pass.

- [ ] **Step 7: Commit.** `git add -A && git commit -m "feat(gateway): scan tool results"`

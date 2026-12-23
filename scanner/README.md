# scanner

A Rust library and command-line tool that finds secrets and personal data in text and JSON.
It replaces each finding with a marker that names the rule, for example `[REDACTED:github_token]`.

The scanner has no network code. A finding holds the rule and the position, never the matched value.

## Build and test

```bash
cargo build --release -p scanner
```

```bash
cargo test -p scanner
```

The binary is `target/release/scanner` under the repository root.

The command line is the `cli` feature, which is on by default. A crate that needs only the library turns it off:

```toml
scanner = { path = "../scanner", default-features = false }
```

## Command line

```
scanner scan   [--config FILE] [--groups LIST] [--json] [--format text|json] [FILE]...
scanner redact [--config FILE] [--groups LIST] [--json] [FILE]
```

`scan` lists findings and never prints a value:

```
$ scanner scan .env config/app.yaml
.env:3:14: aws_access_key_id
config/app.yaml:12:9: github_token
```

- Exit code 0 means clean, 1 means findings, 2 means an error.
- Without a file, the input is stdin, shown as `<stdin>`.
- `--groups` takes a comma-separated list of `secret`, `generic`, `pii`. The default is `secret`.
- `--json` treats each input as one JSON document. A finding then shows its path: `data.json:db.password: generic_key_name`. The root shows as `$`.
- `--format json` prints one JSON object per finding.
- A file that is not UTF-8 text is scanned with each bad byte sequence read as U+FFFD.

`redact` writes the input to stdout with each finding replaced:

```
$ echo "push with ghp_..." | scanner redact
push with [REDACTED:github_token]
```

With `--json`, `redact` writes compact JSON with sorted keys. Numbers keep their digits. It refuses input that is not UTF-8 text.

### As a pre-commit check

Git hooks pass the staged files as arguments. `scan` exits with 1 when a file holds a secret, which stops the commit.

```bash
git diff --cached --name-only --diff-filter=ACM -z | xargs -0 scanner scan
```

This reads the files as they are in the working tree. They can differ from the staged content.

## Rules

Every rule belongs to one group.

| Group | Meaning | Rules |
|---|---|---|
| `secret` | A known format. A match is almost always real. | `aws_access_key_id`, `aws_secret_access_key`, `github_token`, `github_fine_grained_token`, `slack_token`, `stripe_key`, `google_api_key`, `anthropic_api_key`, `openai_api_key`, `private_key`, `jwt`, `url_credentials`, `authorization_header` |
| `generic` | A guess from context. | `generic_assignment`, `high_entropy_string`, `generic_key_name` |
| `pii` | Personal data. | `email`, `phone_number`, `payment_card` |

How the rules behave:

- A token is found wherever it stands: after an escaped line break (`\n` in serialized JSON), after `_`, and next to text that is not ASCII.
- A rule redacts only the secret part. In `postgres://app:hunter2@db/x` the password becomes the marker and the rest stays.
- A match must pass a check where a shape alone is weak. A card number needs a valid Luhn checksum. A JWT needs a header with an `alg` member.
- `generic_assignment` reads `name = value`, where the name ends with a word such as `password`, `secret`, `token`, or `api_key`. So `max_tokens` is not a finding.
- `high_entropy_string` flags a run of 32 or more base64 characters with high entropy. Lockfile hashes match it. This is why `generic` is off by default.
- `generic_key_name` applies to JSON only. A string under a key such as `password` or `Authorization` is redacted as a whole.
- `phone_number` reads the international format only: `+`, a country code, then 8 to 15 digits in total.
- Placeholders are not findings: an empty value, `$VAR`, `${VAR}`, `$(command)`, `<your-key>`, `xxxx`, `changeme`, a call such as `get_token()`. The whole value must have that shape. A password that only holds a `$` or a bracket is a finding.
- When findings overlap, they become one marker. A `secret` rule names it before a `generic` rule, and that before a `pii` rule.
- Text inside an existing marker is never a finding. A second pass changes nothing. A finding that touches a marker takes the marker with it, so a marker next to a secret cannot hide the secret.
- Every rule runs in linear time, also on text made to be slow.

Vendors publish the prefixes of their tokens. Most do not publish the length or the character set.
For those, the rules follow the public gitleaks and trufflehog rules, with looser lengths.

## Config

The command line reads the `[scan]` table of a TOML file. The MCP gateway reads the same table from `gateway.toml`.

```toml
[scan]
disable = ["phone_number"]            # rule ids to turn off
allow   = ["AKIAIOSFODNN7EXAMPLE"]    # exact values that are never findings

[[scan.rules]]                        # a custom rule
id      = "employee_id"               # lowercase letters, digits, "_"; starts with a letter
group   = "pii"
pattern = 'EMP-\d{6}'                 # a capture group named `secret` limits the redacted part
```

An invalid pattern, a custom rule with the id of a built-in rule, and an unknown id in `disable` are errors.
The command line ignores other keys and tables in the file.

## Library

```rust
use scanner::{Group, ScanConfig, Scanner};

let scanner = Scanner::new(&ScanConfig::default(), &[Group::Secret])?;

let findings = scanner.scan(text);            // rule, group, byte offsets
let redacted = scanner.redact(text);          // redacted.text borrows the input when it is clean

let mut value: serde_json::Value = serde_json::from_str(json)?;
let findings = scanner.redact_json(&mut value, &["content.*.data"]);
```

- Build a `Scanner` once and share it. It is `Send + Sync`.
- `redact_json` changes string values only. Keys, numbers, booleans, and null stay as they are, so the shape of the document never changes.
- The second argument of `redact_json` lists paths to leave alone. `*` stands for any array index.

## Limits

- No names, postal addresses, or other data that needs a language model to find.
- No national identity numbers. Add a custom rule for the ones you need.
- No secrets in encoded or compressed form, such as the base64 of a file.
- A found secret is never checked against its provider.

## Speed

`cargo bench -p scanner` scans 1 MB of source-like text. Results on an Apple M5, one thread:

| Input | Groups | Time for 1 MB |
|---|---|---|
| No findings | all | 1.7 ms |
| No findings | `secret` | 1.8 ms |
| 256 tokens | all | 3.3 ms |
| 256 tokens | `secret` | 1.7 ms |

One pass over the text selects the rules that can match. Text that no rule can match costs that one pass.

## Code map

| File | Job |
|---|---|
| `src/lib.rs` | Public types: `Group`, `Finding`, `marker`, `rule_ids` |
| `src/scanner.rs` | `Scanner`: rule selection, `scan`, overlap merge, `redact` |
| `src/builtin.rs` | The built-in rule table |
| `src/check.rs` | Checks that confirm a match: Luhn, entropy, JWT header, placeholders |
| `src/json.rs` | `redact_json`, skip paths, the JSON key rule |
| `src/config.rs` | The `[scan]` table |
| `src/error.rs` | Config errors |
| `src/main.rs` | The `scanner` command |

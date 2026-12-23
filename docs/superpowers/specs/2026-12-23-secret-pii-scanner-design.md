# Secret and PII scanner: design

Date: 2026-12-23. Status: draft, waits for approval.

## Intent

The scanner finds secrets and personal data in text and replaces them with a marker.
It is a Rust library with a command-line tool.
The MCP gateway uses it on tool calls. The governance SDK uses the same code from TypeScript.

Today a secret in a tool argument lands in the audit log in clear text.
A secret in a tool result reaches the model untouched.
`docs/TECHNICAL_DESIGN.md` asks for "No full secret/PII payloads in audit logs", and no code enforces it.

## Goals

- Find secrets and personal data in plain text and in JSON values.
- Replace each finding with a marker that names the rule, for example `[REDACTED:github_token]`.
- Keep false alarms low enough that the gateway can change live tool results by default.
- Give the gateway, the command line, and Node one engine with one rule set.

## Non-goals (this design)

- Names, postal addresses, and other data that needs a language model to find.
- National identity numbers as built-in rules. A custom rule can add one.
- Secrets in encoded or compressed form (base64 of a file, an archive, an image).
- MCP messages other than `tools/call` (see "Known gaps").
- A check of a found secret against its provider.

## Anti-goals

- The scanner never sends data anywhere. It has no network code.
- A finding never holds the matched value. It is safe to log a finding.
- Redaction never changes the type or the shape of a JSON value. Only string content changes.
- A rule never takes more than linear time. All patterns use the `regex` crate, which has no backtracking.
- No `unsafe` code.

## Approaches

1. Rule table with checks (picked). Each rule has an id, a group, a regex, and an optional check. A `RegexSet` pass over the text selects the rules that can match. Only those rules run in full.
2. One combined regex. Simpler, with no place for a checksum or an entropy check. False alarms make live redaction unusable.
3. Wrap an existing scanner binary. It adds a run-time dependency and cannot load into Node.

Approach 1 is picked because checks are what make a finding trustworthy, and a new rule is one table entry.

For Node, a native addon built with `napi-rs` is picked over a WebAssembly build.
The addon is faster and the package is private to this repository, so one binary per platform is no burden.

## Parts

```
Cargo.toml            workspace: gateway, scanner
scanner/              Rust library and the `scanner` binary
gateway/              uses the library through a path dependency
packages/scanner/     Node addon and its npm package (milestone 3)
```

- `scanner::rules`: the built-in rule table and the checks (Luhn, entropy, JWT header).
- `scanner::Scanner`: compiled rules for one set of groups. Built once, then shared. `Send + Sync`.
- `scanner::config`: the `[scan]` tables, shared by the command line and the gateway.
- `scanner` binary: `scan` and `redact` commands.

The repository gets a Cargo workspace at its root. `gateway/Cargo.lock` moves to the root so the gateway keeps its dependency versions.

## Rules

Every rule belongs to one group.

| Group | Meaning | Built-in rules |
|---|---|---|
| `secret` | A known format. A match is almost always real. | Cloud access key ids, API tokens with a vendor prefix (GitHub, Slack, Stripe, Google, Anthropic, OpenAI), private key blocks, JWTs, credentials inside a URL, `Authorization` header values |
| `generic` | A guess from context. | A value assigned to a name such as `password`, `secret`, `token`, or `api_key`; a long random string, judged by entropy |
| `pii` | Personal data. | Email addresses, phone numbers in international format (`+` and country code), payment card numbers that pass the Luhn check |

- A rule redacts only the secret part. In `postgres://app:hunter2@db/x` the password becomes the marker and the rest stays.
- A private key block is replaced as one piece, also when its line breaks arrive as the two characters `\n`.
- When two findings overlap, they merge into one marker. The rule from the `secret` group names it, then `generic`, then `pii`.
- Placeholders are not findings: empty values, `${VAR}`, `<your-key>`, `xxxx`, `changeme`, and the same in other letter cases.
- The marker matches no rule. A second pass over redacted text finds nothing.

Exact patterns are set in the implementation plan. Each one is checked against the vendor's own format description.

## Library behaviour

- `scan(text)` returns findings: rule id, group, start and end as byte offsets. Findings come in text order.
- `redact(text)` returns the redacted text and the findings. Clean text comes back without a copy.
- `redact_json(value)` walks a JSON value. It scans every string value and returns findings with a JSON path. Keys are never changed. Numbers, booleans, and null are never scanned.
- In JSON, a string value under a key named like a secret (`password`, `token`, `api_key`, `authorization`, and similar) is a `generic` finding as a whole.
- The caller may name paths to skip. A path is a list of keys, and `*` stands for any array index. A key name alone, at any depth, is not a skip.
- The gateway skips exactly two paths in a tool result: `content.*.data` and `content.*.resource.blob`. They hold base64 payloads. Everything under `structuredContent` is scanned, also a key named `data`.
- Invalid options fail at construction with an error that names the rule. A scan never fails.

## Configuration

The same tables work in a scanner config file and under `[scan]` in `gateway.toml`.

```toml
[scan]
disable = ["phone_number"]            # rule ids to turn off
allow   = ["AKIAIOSFODNN7EXAMPLE"]    # exact values that are never findings

[[scan.rules]]                        # a custom rule
id      = "employee_id"
group   = "pii"
pattern = 'EMP-\d{6}'                 # a capture group named `secret` limits the redacted part
```

Gateway-only settings, with their defaults:

```toml
[scan.audit]
groups = ["secret", "generic", "pii"]

[scan.results]
action = "redact"                     # "off", "redact", or "block"
groups = ["secret"]

[scan.arguments]
action = "off"
groups = ["secret"]
```

A custom rule with the id of a built-in rule is a config error. So is an invalid pattern or an unknown group.

## Command line

```
scanner scan   [--config FILE] [--groups LIST] [--json] [--format text|json] [FILE]...
scanner redact [--config FILE] [--groups LIST] [--json] [FILE]
```

- `--groups` takes a comma-separated list. The default is `secret`. The `generic` group flags lockfile hashes and the `pii` group flags every email address, so neither is on by default.
- `scan` reads each named file, or stdin when no file is named. `--json` treats each input as one JSON document.
- `scan` prints one line per finding: `file:line:column: rule`. Stdin shows as `<stdin>`. It never prints the value.
- Exit code 1 means findings, 0 means clean, 2 means an error. A pre-commit check can pass its file list straight to `scan`.
- `redact` reads one file or stdin and writes the redacted input to stdout.

## Gateway behaviour

- Scanning is on by default. `action = "off"` and an empty `groups` list turn a target off.
- Audit: arguments and the `detail` text pass through the audit scanner before they are written. `log_arguments = false` still removes arguments entirely.
- Arguments: the scan runs after policy allows the call and before the cache lookup.
  - `off`: the call passes as it is.
  - `redact`: the server receives the redacted arguments. The cache key uses the redacted arguments.
  - `block`: the client gets a tool result with `isError: true` that names the rule and the argument path. The call does not reach the server. Outcome `denied`.
- Results: the scan runs on the `result` of a `tools/call` response, also when `isError` is true.
  - No finding: the client gets the server's bytes unchanged, as today.
  - `redact`: the client gets the gateway's serialization of the redacted result. The cache stores the redacted result. Outcome stays `ok` or `tool_error`.
  - `block`: the client gets a tool result with `isError: true` that names the rules. Nothing is cached. New outcome `result_blocked`.
- The audit record gains `findings`, left out when empty: a list of `{ "where": "arguments" | "result", "rule": "...", "count": n }`.
  - `where: "arguments"` comes from the audit scanner, with the audit groups. It runs once for every record of a call that has arguments, also for `denied` and `dropped_no_id` records.
  - It reads the arguments as the client sent them. It runs also when `log_arguments = false`. With `scan.audit.groups = []` there are no argument findings.
  - `where: "result"` comes from the results scanner, with the results groups. The audit log never holds the result itself.
  - The arguments target is a separate scan. It runs only when its action is not `off`. Its effect shows in the outcome and in `detail`.
- A cached result was scanned when it was stored. A cache hit is not scanned again and its record has no result findings.

Known cost of the marker: a model that reads a file with a marker in it can write the marker back to the file. The gateway README states this.

## Known gaps

- Results of `resources/read` and `prompts/get`, server notifications, and JSON-RPC error messages to the client are not scanned. The gateway README lists them.
- The gateway runs on one thread, and a scan is synchronous. A very large result delays timers for the length of the scan. The benchmark below sizes this.

## Milestones

1. Scanner library and command line. Built-in rules, config, benchmark.
2. Gateway use. Audit redaction, the two traffic targets, `findings` in audit records, README.
3. Node addon. `packages/scanner` exposes `scan`, `redact`, and `redactValue`. The governance SDK gains an optional `redact` option for audit `inputs` and `outputs`, and the README shows the addon in the LangSmith `redact` slot.

The first plan covers milestones 1 and 2. Milestone 3 gets its own plan.

## Testing

- Each rule has tests for true matches and for near misses that must not match.
- Properties: redaction is idempotent, redacted text has no findings, a finding never holds its value, JSON shape and types survive redaction.
- Test values that look like live secrets are assembled at run time from pieces. No complete token literal is in the repository, so a host's push protection does not reject a commit.
- Gateway end-to-end tests run the fake MCP server with secrets in arguments and results, for each action.
- A `criterion` benchmark scans 1 MB of clean text and 1 MB of text with findings. The README records the result. If 1 MB of clean text takes more than 100 ms, the rule selection is revisited before milestone 2.

## Constraints

- Rust stable, edition 2024. macOS and Linux.
- The gateway enables `arbitrary_precision` in `serde_json`. The scanner must work with and without it, and it never reads or writes numbers.
- The Node addon may need to stay outside the Cargo workspace, because `arbitrary_precision` can break value conversion in `napi`. Milestone 3 decides this.

## Left to the builder

- The exact regex of each rule and the entropy threshold.
- Module layout inside `scanner/`, the error type, and the shape of the public structs.
- How the gateway holds its scanners (one per target).
- Wording of block messages and of command-line output.

## Amendments after the branch review

The review of the first build changed these points. The code and the READMEs follow this section where it differs from the text above or from the plan.

- Rules do not start with `\b`. A token is found after an escaped line break (`\n` in serialized JSON), after `_`, and next to non-ASCII text. Rules whose prefix can end a word (`sk_`, `xapp`, `AKIA`) use an explicit guard.
- A placeholder is a whole value with the shape of a variable reference or a call. A value that only holds `$` or `(` is a finding.
- A finding that touches a marker takes the marker with it. Only a match that lies inside one marker is dropped.
- `url_credentials` accepts no quote, bracket, backslash, `?`, or `#` in the user or the password.
- `aws_secret_access_key` also reads the name `SecretAccessKey`.
- The gateway applies the results target to server lines it cannot read as one message, and to responses whose id matches no request. `redact` forwards the line with markers, `block` drops it, and both warn on stderr.
- The `scanner` binary is the `cli` feature of the crate. It turns on exact numbers for `redact --json`. The gateway uses the library without it.

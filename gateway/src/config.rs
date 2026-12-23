//! The `gateway.toml` schema, its defaults, and the lookups the proxy needs.
//!
//! Every section is optional. An empty file gives a gateway that only audits.
//! Unknown fields are errors, so a typo cannot silently turn a rule off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use scanner::{CustomRule, Group};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub audit: AuditConfig,
    pub policy: PolicyConfig,
    pub timeouts: TimeoutConfig,
    pub retry: RetryConfig,
    pub shutdown: ShutdownConfig,
    pub scan: ScanSection,
    /// Settings for single tools. The key is the exact tool name.
    pub tools: HashMap<String, ToolConfig>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditConfig {
    /// Where the audit records go. A relative path is resolved against the config file's folder.
    pub path: PathBuf,
    /// `false` leaves tool arguments out of the audit records.
    pub log_arguments: bool,
}

impl Default for AuditConfig {
    fn default() -> Self {
        AuditConfig {
            path: PathBuf::from("mcp-gateway-audit.jsonl"),
            log_arguments: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyConfig {
    /// What happens to a tool that no list and no rule matches.
    pub default: DefaultAction,
    /// Tool name patterns that pass when `default` is `deny`. `*` matches any run of characters.
    pub allow: Vec<String>,
    /// Tool name patterns that are always blocked.
    pub deny: Vec<String>,
    pub argument_rules: Vec<ArgumentRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultAction {
    #[default]
    Allow,
    Deny,
}

/// Blocks a call when one of its arguments matches a regex.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArgumentRule {
    /// Tool name pattern this rule applies to.
    pub tool: String,
    /// Dot path into the arguments, like `options.target`.
    pub path: String,
    /// Regex. A match blocks the call.
    pub pattern: String,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TimeoutConfig {
    /// Timeout for every tool without its own. Absent means no timeout.
    pub default_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryConfig {
    /// Total attempts per call, the first one included.
    pub max_attempts: u32,
    /// Wait between two attempts.
    pub backoff_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        RetryConfig {
            max_attempts: 3,
            backoff_ms: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShutdownConfig {
    /// How long the server gets to exit by itself before the gateway kills it.
    pub grace_ms: u64,
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        ShutdownConfig { grace_ms: 2000 }
    }
}

/// What the gateway scans for secrets and personal data, and what it does with a finding.
///
/// `disable`, `allow`, and `rules` are the scanner's own settings. The
/// `scanner` command reads the same three keys from this table.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanSection {
    /// Rule ids to turn off.
    pub disable: Vec<String>,
    /// Exact values that are never findings.
    pub allow: Vec<String>,
    /// Rules added to the built-in ones.
    pub rules: Vec<CustomRule>,
    pub audit: ScanAudit,
    pub results: ScanResults,
    pub arguments: ScanArguments,
}

/// The audit log never holds what these groups find. An empty list turns the redaction off.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanAudit {
    pub groups: Vec<Group>,
}

impl Default for ScanAudit {
    fn default() -> Self {
        ScanAudit {
            groups: Group::ALL.to_vec(),
        }
    }
}

/// Tool results on their way to the client.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanResults {
    pub action: ScanAction,
    pub groups: Vec<Group>,
}

impl Default for ScanResults {
    fn default() -> Self {
        // Only known formats by default. A guess that is wrong would damage
        // text the model reads, and personal data is what many tools are for.
        ScanResults {
            action: ScanAction::Redact,
            groups: vec![Group::Secret],
        }
    }
}

/// Tool arguments on their way to the server.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanArguments {
    pub action: ScanAction,
    pub groups: Vec<Group>,
}

impl Default for ScanArguments {
    fn default() -> Self {
        // Off by default: many tools need a token in their arguments to work.
        ScanArguments {
            action: ScanAction::Off,
            groups: vec![Group::Secret],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanAction {
    /// Do not scan.
    Off,
    /// Replace each finding with a marker and let the message pass.
    Redact,
    /// Answer with an error in place of the message.
    Block,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolConfig {
    pub timeout_ms: Option<u64>,
    /// `true` asserts that the tool is idempotent, so a failed call may run again.
    pub retry: bool,
    /// How long a successful result may be served from the cache. Absent means no caching.
    pub cache_ttl_ms: Option<u64>,
}

impl Config {
    pub fn from_toml(text: &str) -> anyhow::Result<Config> {
        let config: Config = toml::from_str(text).context("invalid gateway config")?;
        if config.retry.max_attempts == 0 {
            bail!("invalid gateway config: retry.max_attempts must be at least 1");
        }
        Ok(config)
    }

    /// Reads the config file. `None` gives the defaults.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config> {
        let Some(path) = path else {
            return Ok(Config::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let mut config =
            Config::from_toml(&text).with_context(|| format!("in {}", path.display()))?;
        if let Some(folder) = path.parent() {
            // `join` keeps an absolute path as it is.
            config.audit.path = folder.join(&config.audit.path);
        }
        Ok(config)
    }

    /// The timeout for one tool: its own setting, else the default.
    pub fn timeout_for(&self, tool: &str) -> Option<Duration> {
        let own = self
            .tools
            .get(tool)
            .and_then(|settings| settings.timeout_ms);
        own.or(self.timeouts.default_ms).map(Duration::from_millis)
    }

    pub fn retry_enabled(&self, tool: &str) -> bool {
        self.tools.get(tool).is_some_and(|settings| settings.retry)
    }

    pub fn cache_ttl(&self, tool: &str) -> Option<Duration> {
        self.tools
            .get(tool)?
            .cache_ttl_ms
            .map(Duration::from_millis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
        [audit]
        path = "/var/log/gw.jsonl"
        log_arguments = false

        [policy]
        default = "deny"
        allow = ["read_*"]
        deny = ["delete_*"]

        [[policy.argument_rules]]
        tool = "write_file"
        path = "path"
        pattern = "^/etc/"

        [timeouts]
        default_ms = 30000

        [retry]
        max_attempts = 5
        backoff_ms = 50

        [shutdown]
        grace_ms = 100

        [tools.search]
        timeout_ms = 5000
        retry = true
        cache_ttl_ms = 60000
    "#;

    #[test]
    fn empty_text_gives_defaults() {
        let config = Config::from_toml("").unwrap();
        assert_eq!(config.audit.path, PathBuf::from("mcp-gateway-audit.jsonl"));
        assert!(config.audit.log_arguments);
        assert_eq!(config.policy.default, DefaultAction::Allow);
        assert!(config.policy.allow.is_empty());
        assert!(config.policy.deny.is_empty());
        assert!(config.policy.argument_rules.is_empty());
        assert_eq!(config.timeouts.default_ms, None);
        assert_eq!(config.retry.max_attempts, 3);
        assert_eq!(config.retry.backoff_ms, 200);
        assert_eq!(config.shutdown.grace_ms, 2000);
        assert!(config.tools.is_empty());
    }

    #[test]
    fn reads_every_section() {
        let config = Config::from_toml(FULL).unwrap();
        assert_eq!(config.audit.path, PathBuf::from("/var/log/gw.jsonl"));
        assert!(!config.audit.log_arguments);
        assert_eq!(config.policy.default, DefaultAction::Deny);
        assert_eq!(config.policy.allow, ["read_*"]);
        assert_eq!(config.policy.deny, ["delete_*"]);
        assert_eq!(
            config.policy.argument_rules,
            [ArgumentRule {
                tool: "write_file".into(),
                path: "path".into(),
                pattern: "^/etc/".into()
            }]
        );
        assert_eq!(config.timeouts.default_ms, Some(30000));
        assert_eq!(config.retry.max_attempts, 5);
        assert_eq!(config.retry.backoff_ms, 50);
        assert_eq!(config.shutdown.grace_ms, 100);
        let search = &config.tools["search"];
        assert_eq!(search.timeout_ms, Some(5000));
        assert!(search.retry);
        assert_eq!(search.cache_ttl_ms, Some(60000));
    }

    #[test]
    fn rejects_unknown_field() {
        let error = Config::from_toml("[policy]\ndefualt = \"deny\"").unwrap_err();
        assert!(format!("{error:#}").contains("defualt"), "error: {error:#}");
    }

    #[test]
    fn rejects_unknown_section() {
        assert!(Config::from_toml("[polcy]\ndefault = \"deny\"").is_err());
    }

    #[test]
    fn rejects_argument_rule_with_missing_field() {
        let text = "[[policy.argument_rules]]\ntool = \"x\"\npath = \"p\"";
        assert!(Config::from_toml(text).is_err());
    }

    #[test]
    fn rejects_zero_max_attempts() {
        let error = Config::from_toml("[retry]\nmax_attempts = 0").unwrap_err();
        assert!(
            format!("{error:#}").contains("max_attempts"),
            "error: {error:#}"
        );
    }

    #[test]
    fn tool_timeout_overrides_default() {
        let config = Config::from_toml(
            "[timeouts]\ndefault_ms = 1000\n[tools.slow]\ntimeout_ms = 50\n[tools.other]\nretry = true",
        )
        .unwrap();
        assert_eq!(config.timeout_for("slow"), Some(Duration::from_millis(50)));
        assert_eq!(
            config.timeout_for("echo"),
            Some(Duration::from_millis(1000))
        );
        assert_eq!(
            config.timeout_for("other"),
            Some(Duration::from_millis(1000))
        );
    }

    #[test]
    fn no_timeout_unless_configured() {
        let config = Config::from_toml("").unwrap();
        assert_eq!(config.timeout_for("echo"), None);
    }

    #[test]
    fn retry_and_cache_are_off_unless_the_tool_sets_them() {
        let config = Config::from_toml(FULL).unwrap();
        assert!(config.retry_enabled("search"));
        assert!(!config.retry_enabled("echo"));
        assert_eq!(
            config.cache_ttl("search"),
            Some(Duration::from_millis(60000))
        );
        assert_eq!(config.cache_ttl("echo"), None);
    }

    #[test]
    fn load_without_a_path_gives_defaults() {
        let config = Config::load(None).unwrap();
        assert_eq!(config, Config::from_toml("").unwrap());
    }

    #[test]
    fn load_resolves_audit_path_against_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.toml");
        std::fs::write(&path, "[audit]\npath = \"logs/a.jsonl\"").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.audit.path, dir.path().join("logs/a.jsonl"));
    }

    #[test]
    fn load_keeps_an_absolute_audit_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.toml");
        std::fs::write(&path, "[audit]\npath = \"/var/log/a.jsonl\"").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(config.audit.path, PathBuf::from("/var/log/a.jsonl"));
    }

    #[test]
    fn load_names_a_missing_file() {
        let error = Config::load(Some(Path::new("/no/such/gateway.toml"))).unwrap_err();
        assert!(
            format!("{error:#}").contains("/no/such/gateway.toml"),
            "error: {error:#}"
        );
    }

    // ---- [scan] ----

    #[test]
    fn scan_defaults() {
        let scan = Config::from_toml("").unwrap().scan;
        assert_eq!(
            scan.audit.groups,
            [Group::Secret, Group::Generic, Group::Pii]
        );
        assert_eq!(scan.results.action, ScanAction::Redact);
        assert_eq!(scan.results.groups, [Group::Secret]);
        assert_eq!(scan.arguments.action, ScanAction::Off);
        assert_eq!(scan.arguments.groups, [Group::Secret]);
        assert!(scan.disable.is_empty() && scan.allow.is_empty() && scan.rules.is_empty());
    }

    #[test]
    fn scan_section_reads_every_key() {
        let scan = Config::from_toml(
            r#"
            [scan]
            disable = ["phone_number"]
            allow = ["AKIAIOSFODNN7EXAMPLE"]

            [[scan.rules]]
            id = "emp"
            group = "pii"
            pattern = 'EMP-\d{6}'

            [scan.audit]
            groups = []

            [scan.results]
            action = "block"

            [scan.arguments]
            action = "redact"
            groups = ["secret", "pii"]
            "#,
        )
        .unwrap()
        .scan;
        assert_eq!(scan.disable, ["phone_number"]);
        assert_eq!(scan.allow, ["AKIAIOSFODNN7EXAMPLE"]);
        assert_eq!(scan.rules.len(), 1);
        assert_eq!(scan.rules[0].id, "emp");
        assert_eq!(scan.rules[0].group, Group::Pii);
        assert_eq!(scan.rules[0].pattern, r"EMP-\d{6}");
        assert!(scan.audit.groups.is_empty());
        assert_eq!(scan.results.action, ScanAction::Block);
        assert_eq!(scan.arguments.action, ScanAction::Redact);
        assert_eq!(scan.arguments.groups, [Group::Secret, Group::Pii]);
    }

    #[test]
    fn a_partial_target_keeps_its_other_default() {
        let scan = Config::from_toml("[scan.results]\ngroups = [\"pii\"]")
            .unwrap()
            .scan;
        assert_eq!(scan.results.action, ScanAction::Redact);
        assert_eq!(scan.results.groups, [Group::Pii]);

        let scan = Config::from_toml("[scan.arguments]\naction = \"block\"")
            .unwrap()
            .scan;
        assert_eq!(scan.arguments.action, ScanAction::Block);
        assert_eq!(scan.arguments.groups, [Group::Secret]);
    }

    #[test]
    fn scan_section_rejects_unknown_keys_and_values() {
        for bad in [
            "[scan]\ndisabel = []",
            "[scan.results]\naction = \"drop\"",
            "[scan.audit]\ngroups = [\"other\"]",
            "[scan.audit]\naction = \"off\"",
            "[[scan.rules]]\nid = \"emp\"\ngroup = \"pii\"\npatern = \"x\"",
        ] {
            assert!(Config::from_toml(bad).is_err(), "{bad}");
        }
    }
}

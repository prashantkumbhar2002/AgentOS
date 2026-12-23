//! The `[scan]` table: which rules run and which custom rules exist.

use serde::Deserialize;

use crate::Group;

/// The rule settings that every user of the scanner shares.
///
/// Unknown keys are ignored here, so the command line can read this table out
/// of a `gateway.toml`, where it also holds the gateway's own settings.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ScanConfig {
    /// Rule ids to turn off.
    pub disable: Vec<String>,
    /// Exact values that are never findings.
    pub allow: Vec<String>,
    /// Rules added to the built-in ones.
    pub rules: Vec<CustomRule>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRule {
    /// Lowercase letters, digits, and `_`, starting with a letter. The marker shows it.
    pub id: String,
    pub group: Group,
    /// A regex. A capture group named `secret` limits the part that is redacted.
    pub pattern: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_scan_table() {
        let config: ScanConfig = toml::from_str(
            "disable = [\"email\"]\nallow = [\"x\"]\n[[rules]]\nid = \"emp\"\ngroup = \"pii\"\npattern = 'EMP-\\d{6}'\n[audit]\ngroups = []",
        )
        .unwrap();
        assert_eq!(config.disable, ["email"]);
        assert_eq!(config.allow, ["x"]);
        assert_eq!(
            config.rules,
            [CustomRule {
                id: "emp".into(),
                group: Group::Pii,
                pattern: r"EMP-\d{6}".into(),
            }]
        );
    }

    #[test]
    fn an_empty_table_gives_the_defaults() {
        let config: ScanConfig = toml::from_str("").unwrap();
        assert_eq!(config, ScanConfig::default());
    }

    #[test]
    fn rejects_an_unknown_group() {
        let result = toml::from_str::<ScanConfig>(
            "[[rules]]\nid = \"emp\"\ngroup = \"other\"\npattern = \"x\"",
        );
        assert!(result.is_err());
    }

    #[test]
    fn rejects_an_unknown_rule_field() {
        let result = toml::from_str::<ScanConfig>(
            "[[rules]]\nid = \"emp\"\ngroup = \"pii\"\npatern = \"x\"",
        );
        assert!(result.is_err());
    }
}

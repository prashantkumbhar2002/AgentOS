//! `sandbox.toml`: limits, the tool entry, the run log, and the scan rules for the log.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::engine::Limits;

/// The whole config file. Every key is optional. Unknown keys are an error.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub limits: Limits,
    pub tools: ToolsSection,
    pub log: LogSection,
    pub scan: ScanSection,
}

/// `[tools]`: how the sandbox shows itself and the other tools to the model.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsSection {
    /// The name of the sandbox's own tool.
    pub name: String,
    /// Remove every other tool from the tool list.
    pub hide_others: bool,
    /// Past this size, the typed API uses its short form.
    pub api_max_bytes: usize,
}

impl Default for ToolsSection {
    fn default() -> Self {
        ToolsSection {
            name: "run_code".to_string(),
            hide_others: false,
            api_max_bytes: 32_768,
        }
    }
}

/// `[log]`: the run log.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogSection {
    pub path: PathBuf,
    /// Log the code of each run, after the scanner redacts it.
    pub code: bool,
}

impl Default for LogSection {
    fn default() -> Self {
        LogSection {
            path: PathBuf::from("sandbox-runs.jsonl"),
            code: true,
        }
    }
}

/// `[scan]`: the scanner rules for the logged code. Same keys as in `gateway.toml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanSection {
    pub disable: Vec<String>,
    pub allow: Vec<String>,
    pub rules: Vec<scanner::CustomRule>,
}

impl SandboxConfig {
    pub fn from_toml(text: &str) -> anyhow::Result<SandboxConfig> {
        let config: SandboxConfig = toml::from_str(text)?;
        config.check()?;
        Ok(config)
    }

    /// Reads the file. Without a path, every key has its default.
    ///
    /// A relative `log.path` is relative to the folder of the config file.
    pub fn load(path: Option<&Path>) -> anyhow::Result<SandboxConfig> {
        let Some(path) = path else {
            return Ok(SandboxConfig::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let mut config =
            SandboxConfig::from_toml(&text).with_context(|| format!("in {}", path.display()))?;
        if let Some(folder) = path.parent() {
            // `join` keeps an absolute path as it is.
            config.log.path = folder.join(&config.log.path);
        }
        Ok(config)
    }

    fn check(&self) -> anyhow::Result<()> {
        let limits = &self.limits;
        for (name, value) in [
            ("memory_mb", limits.memory_mb),
            ("compute_ms", limits.compute_ms),
            ("timeout_ms", limits.timeout_ms),
            ("max_tool_calls", u64::from(limits.max_tool_calls)),
            ("max_output_bytes", limits.max_output_bytes as u64),
            ("max_code_bytes", limits.max_code_bytes as u64),
            ("max_concurrent_runs", limits.max_concurrent_runs as u64),
        ] {
            if value == 0 {
                bail!("limits.{name} must be above zero");
            }
        }
        if self.tools.api_max_bytes == 0 {
            bail!("tools.api_max_bytes must be above zero");
        }
        if !is_identifier(&self.tools.name) {
            bail!(
                "tools.name \"{}\" is not a valid tool name: use letters, digits, and _, and do not start with a digit",
                self.tools.name
            );
        }
        Ok(())
    }
}

/// `[a-zA-Z_][a-zA-Z0-9_]*`
fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let config = SandboxConfig::from_toml("").unwrap();
        assert_eq!(config, SandboxConfig::default());
        assert_eq!(config.limits.memory_mb, 64);
        assert_eq!(config.limits.compute_ms, 2000);
        assert_eq!(config.limits.timeout_ms, 60_000);
        assert_eq!(config.limits.max_tool_calls, 50);
        assert_eq!(config.limits.max_output_bytes, 1_048_576);
        assert_eq!(config.limits.max_code_bytes, 262_144);
        assert_eq!(config.limits.max_concurrent_runs, 4);
        assert_eq!(config.tools.name, "run_code");
        assert!(!config.tools.hide_others);
        assert_eq!(config.tools.api_max_bytes, 32_768);
        assert_eq!(config.log.path, PathBuf::from("sandbox-runs.jsonl"));
        assert!(config.log.code);
        assert_eq!(config.scan, ScanSection::default());
    }

    #[test]
    fn reads_every_key() {
        let config = SandboxConfig::from_toml(
            r#"
            [limits]
            memory_mb = 32
            compute_ms = 500
            timeout_ms = 9000
            max_tool_calls = 7
            max_output_bytes = 1000
            max_code_bytes = 2000
            max_concurrent_runs = 2

            [tools]
            name = "execute"
            hide_others = true
            api_max_bytes = 4096

            [log]
            path = "runs.jsonl"
            code = false

            [scan]
            disable = ["email"]
            allow = ["example-value"]

            [[scan.rules]]
            id = "ticket"
            group = "generic"
            pattern = "TICKET-[0-9]+"
            "#,
        )
        .unwrap();
        assert_eq!(config.limits.memory_mb, 32);
        assert_eq!(config.limits.compute_ms, 500);
        assert_eq!(config.limits.timeout_ms, 9000);
        assert_eq!(config.limits.max_tool_calls, 7);
        assert_eq!(config.limits.max_output_bytes, 1000);
        assert_eq!(config.limits.max_code_bytes, 2000);
        assert_eq!(config.limits.max_concurrent_runs, 2);
        assert_eq!(config.tools.name, "execute");
        assert!(config.tools.hide_others);
        assert_eq!(config.tools.api_max_bytes, 4096);
        assert_eq!(config.log.path, PathBuf::from("runs.jsonl"));
        assert!(!config.log.code);
        assert_eq!(config.scan.disable, ["email"]);
        assert_eq!(config.scan.allow, ["example-value"]);
        assert_eq!(config.scan.rules[0].id, "ticket");
    }

    #[test]
    fn rejects_an_unknown_key() {
        for text in [
            "nonsense = 1",
            "[limits]\nmemory = 1",
            "[tools]\nhide = true",
            "[log]\nfile = \"x\"",
            "[scan]\ngroups = []",
            "[[scan.rules]]\nid = \"a\"\ngroup = \"pii\"\npattern = \"x\"\nextra = 1",
        ] {
            assert!(SandboxConfig::from_toml(text).is_err(), "{text}");
        }
    }

    #[test]
    fn rejects_a_zero_limit() {
        for key in [
            "memory_mb",
            "compute_ms",
            "timeout_ms",
            "max_tool_calls",
            "max_output_bytes",
            "max_code_bytes",
            "max_concurrent_runs",
        ] {
            let error = SandboxConfig::from_toml(&format!("[limits]\n{key} = 0")).unwrap_err();
            assert!(error.to_string().contains(key), "{error}");
        }
    }

    #[test]
    fn rejects_a_tool_name_that_is_not_an_identifier() {
        for name in ["", "run-code", "1run", "run code", "tools.run"] {
            let text = format!("[tools]\nname = \"{name}\"");
            assert!(SandboxConfig::from_toml(&text).is_err(), "{name:?}");
        }
        assert!(SandboxConfig::from_toml("[tools]\nname = \"_exec2\"").is_ok());
    }

    #[test]
    fn a_relative_log_path_is_relative_to_the_config_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sandbox.toml");
        std::fs::write(&path, "[log]\npath = \"logs/runs.jsonl\"").unwrap();
        let config = SandboxConfig::load(Some(&path)).unwrap();
        assert_eq!(config.log.path, folder.path().join("logs/runs.jsonl"));

        std::fs::write(&path, "[log]\npath = \"/var/log/runs.jsonl\"").unwrap();
        let config = SandboxConfig::load(Some(&path)).unwrap();
        assert_eq!(config.log.path, PathBuf::from("/var/log/runs.jsonl"));

        assert_eq!(SandboxConfig::load(None).unwrap(), SandboxConfig::default());
    }
}

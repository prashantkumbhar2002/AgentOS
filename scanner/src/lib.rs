//! Finds secrets and personal data in text and replaces them with markers.
//!
//! The library has no network code and prints nothing.
#![forbid(unsafe_code)]

mod builtin;
mod check;
mod config;
mod error;
mod json;
mod scanner;

use serde::{Deserialize, Serialize};

pub use config::{CustomRule, ScanConfig};
pub use error::Error;
pub use json::JsonFinding;
pub use scanner::{Redacted, Scanner};

/// What kind of data a rule finds.
///
/// The order is the marker priority. When findings overlap, a `Secret` rule
/// names the merged finding before a `Generic` rule, and that before `Pii`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// A known format. A match is almost always real.
    Secret,
    /// A guess from context, like a value assigned to `password`.
    Generic,
    /// Personal data.
    Pii,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Secret, Group::Generic, Group::Pii];
}

/// One match in a text. It never holds the matched text, so it is safe to log.
///
/// The offsets are bytes into the scanned text, always on character boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: String,
    pub group: Group,
    pub start: usize,
    pub end: usize,
}

/// The id of every built-in rule: the rule table in its order, then the JSON key rule.
pub fn rule_ids() -> Vec<&'static str> {
    builtin::BUILTIN
        .iter()
        .map(|spec| spec.id)
        .chain([scanner::KEY_NAME_RULE])
        .collect()
}

/// The text that replaces a finding. `marker("email")` gives `[REDACTED:email]`.
pub fn marker(rule: &str) -> String {
    format!("[REDACTED:{rule}]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_names_the_rule() {
        assert_eq!(marker("email"), "[REDACTED:email]");
    }

    #[test]
    fn secret_sorts_first() {
        assert!(Group::Secret < Group::Generic && Group::Generic < Group::Pii);
    }

    #[test]
    fn group_reads_from_snake_case() {
        assert_eq!(
            serde_json::from_str::<Group>("\"pii\"").unwrap(),
            Group::Pii
        );
        assert!(serde_json::from_str::<Group>("\"other\"").is_err());
    }
}

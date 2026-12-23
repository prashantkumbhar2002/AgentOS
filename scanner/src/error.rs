//! What can be wrong with a scanner's options.

use std::fmt;

/// An invalid option. Every message names the rule id.
#[derive(Debug)]
pub enum Error {
    /// A rule's pattern is not a valid regex.
    InvalidPattern { rule: String, source: regex::Error },
    /// A rule id that a marker cannot show.
    InvalidRuleId { rule: String },
    /// A custom rule uses the id of a built-in rule or of another custom rule.
    DuplicateRule { rule: String },
    /// `disable` names a rule that does not exist.
    UnknownRule { rule: String },
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidPattern { rule, source } => {
                write!(
                    formatter,
                    "rule \"{rule}\" has an invalid pattern: {source}"
                )
            }
            Error::InvalidRuleId { rule } => write!(
                formatter,
                "rule id \"{rule}\" is invalid: use lowercase letters, digits, and \"_\", starting with a letter"
            ),
            Error::DuplicateRule { rule } => {
                write!(formatter, "rule id \"{rule}\" is already in use")
            }
            Error::UnknownRule { rule } => {
                write!(formatter, "\"disable\" names the unknown rule \"{rule}\"")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::InvalidPattern { source, .. } => Some(source),
            _ => None,
        }
    }
}

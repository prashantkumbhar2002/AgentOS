//! The built-in rule table.

use crate::Group;
use crate::check::Check;

/// One built-in rule, before its pattern is compiled.
pub(crate) struct RuleSpec {
    pub id: &'static str,
    pub group: Group,
    /// A capture group named `secret` limits the part that is redacted.
    pub pattern: &'static str,
    /// Confirms a match. `None` accepts every match.
    pub check: Option<Check>,
}

/// The order matters: when two findings of one group overlap, the earlier rule names the marker.
pub(crate) const BUILTIN: &[RuleSpec] = &[];

//! What a script can do and what it gets back.

mod common;

use sandbox::Outcome;

#[test]
fn runs_a_script_and_returns_its_value() {
    let report = common::run("return 1 + 1;");
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.value.as_deref(), Some("2"));
}

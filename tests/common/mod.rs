//! Shared by the test files that need tools of the machine (python, npm,
//! lsof, uv …): what a missing tool means on a developer's machine and in CI.

use std::io::Write;

/// True on a CI runner (`CI=true`, which GitHub Actions sets).
pub fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| v == "true")
}

/// Says what a test did that a pass does not show (a test that was skipped, or
/// one that needs a real tool and ran). The line goes to stderr and, when the
/// CI sets them, to the file in `DISKY_TEST_NOTES` (the workflow prints it and
/// adds it to the job summary after the tests, because nextest shows no output
/// of a test that passes).
fn note(line: &str) {
    eprintln!("{line}");
    if let Some(path) = std::env::var_os("DISKY_TEST_NOTES") {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "- {line}");
        }
    }
}

/// A test is skipped because `what` is missing here.
pub fn skip(what: &str) {
    note(&format!("SKIPPED: {what}"));
}

/// A test that depends on a real tool ran and passed.
#[allow(dead_code)]
pub fn ran(what: &str) {
    note(&format!("RAN: {what}"));
}

/// `tool` is missing or does not work here. In CI that is a failure for the
/// tools the runners are known to have (`required`), so a runner that loses
/// one cannot turn the tests into silent passes; anywhere else, or for the
/// other tools, the test is skipped with a visible line.
pub fn tool_missing(tool: &str, required: &[&str], what: &str) {
    if in_ci() && required.contains(&tool) {
        panic!("{tool} is required in CI and {what}");
    }
    skip(&format!("{tool} {what}"));
}

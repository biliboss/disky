//! Shared by the test files that need tools of the machine (python, npm,
//! lsof, uv …): what a missing tool means on a developer's machine and in CI.

use std::io::Write;

/// True on a CI runner (`CI=true`, which GitHub Actions sets).
pub fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| v == "true")
}

/// A test is skipped because `what` is missing here. The line goes to stderr
/// and, on GitHub Actions, to the job summary, where a skipped test is seen
/// even though the test itself passes.
pub fn skip(what: &str) {
    eprintln!("SKIPPED: {what}");
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(summary) {
            let _ = writeln!(file, "- skipped test: {what}");
        }
    }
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

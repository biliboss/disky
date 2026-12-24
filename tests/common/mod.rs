//! Shared by the test files that need tools of the machine (python, npm,
//! lsof, uv …): what a missing tool means on a developer's machine and in CI.
#![allow(dead_code)]

use disky::plan::Plan;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;

// --- git in the tests ----------------------------------------------------

/// Flags for every git a test starts: `git commit` and friends may start
/// `git maintenance run --auto` detached, and it writes under `.git` (for
/// example `objects/maintenance.lock`) while a test compares the tree before and
/// after a run of disky. With these it never starts. Test files must not skip
/// `.git` in a comparison instead.
pub const GIT_QUIET_ARGS: [&str; 8] = [
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.autoDetach=false",
    "-c",
    "maintenance.autoDetach=false",
];

/// The same, as git config text: for a `.gitconfig` of a test's own HOME (and
/// so for every later git of that HOME, also those of disky and of a test that
/// runs git without the flags).
pub const GIT_QUIET_CONFIG: &str =
    "[gc]\n\tauto = 0\n\tautoDetach = false\n[maintenance]\n\tauto = false\n\tautoDetach = false\n";

/// `git` with [`GIT_QUIET_ARGS`] already given; add the subcommand.
pub fn git_command() -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.args(GIT_QUIET_ARGS);
    command
}

/// Add [`GIT_QUIET_CONFIG`] to `<home>/.gitconfig` (made if missing; added once).
pub fn quiet_gitconfig(home: &Path) {
    let file = home.join(".gitconfig");
    let current = fs::read_to_string(&file).unwrap_or_default();
    if !current.contains("[maintenance]") {
        fs::create_dir_all(home).unwrap();
        fs::write(&file, format!("{current}{GIT_QUIET_CONFIG}")).unwrap();
    }
}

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

// --- the plan schema, checked by a validator that is not ours -------------

#[allow(dead_code)]
/// The schema file, compiled by a validator that is not ours.
pub struct Validator {
    schemas: boon::Schemas,
    whole: boon::SchemaIndex,
    path: boon::SchemaIndex,
}

pub const SCHEMA_URL: &str = "https://disky.dev/schemas/plan-1.json";

impl Validator {
    pub fn new() -> Self {
        let document: Value = serde_json::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/plan.schema.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let mut compiler = boon::Compiler::new();
        compiler.enable_format_assertions();
        compiler.add_resource(SCHEMA_URL, document).unwrap();
        let mut schemas = boon::Schemas::new();
        let whole = compiler.compile(SCHEMA_URL, &mut schemas).unwrap();
        let path = compiler
            .compile(&format!("{SCHEMA_URL}#/$defs/Path"), &mut schemas)
            .unwrap();
        Validator {
            schemas,
            whole,
            path,
        }
    }

    pub fn check(&self, document: &Value) -> Result<(), String> {
        self.schemas
            .validate(document, self.whole)
            .map_err(|e| format!("{e:#}"))
    }

    pub fn accepts_path(&self, path: &str) -> bool {
        self.schemas
            .validate(&Value::String(path.to_string()), self.path)
            .is_ok()
    }
}

pub fn read_plan_text(file: &Path) -> String {
    fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

/// Everything a plan written by the binary must satisfy: the independent
/// schema check, our own reader, and a byte-exact round trip.
pub fn assert_plan_is_sound(validator: &Validator, file: &Path) -> (Plan, Value) {
    assert_plan_text_is_sound(validator, &read_plan_text(file))
}

/// [`assert_plan_is_sound`] for a plan that is already text (a command's stdout).
pub fn assert_plan_text_is_sound(validator: &Validator, text: &str) -> (Plan, Value) {
    let value: Value = serde_json::from_str(text).expect("plan is JSON");
    if let Err(why) = validator.check(&value) {
        panic!("the schema refuses a plan the binary wrote: {why}\n{text}");
    }
    let plan = Plan::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(
        plan.to_json_pretty().trim_end(),
        text.trim_end(),
        "write -> read -> write changed the plan"
    );
    (plan, value)
}

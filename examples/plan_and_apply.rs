//! Plan and apply with the library, in a throwaway folder: `cargo run --example plan_and_apply`.
//! Everything happens inside a temporary home that this program makes and
//! names; it takes no arguments and never reads or touches your real `$HOME`.

use disky::sdk::{self, ApplyOptions, Mode, PathsOptions, Receipt};
use std::{fs, path::Path};

#[allow(dead_code)] // the test of this example calls `run` and has its own entry point
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    println!("{}", run(&fs::canonicalize(tmp.path())?)?.to_json_pretty());
    Ok(())
}

/// Make a project in `<base>/home`, plan to remove its `node_modules`, look
/// (dry run), then remove it. Returns the receipt.
pub fn run(base: &Path) -> Result<Receipt, Box<dyn std::error::Error>> {
    let home = base.join("home");
    let modules = home.join("app/node_modules");
    fs::create_dir_all(&modules)?;
    for file in [
        "package.json",
        "package-lock.json",
        "node_modules/.package-lock.json",
    ] {
        fs::write(home.join("app").join(file), "{}")?;
    }
    fs::write(modules.join("big.bin"), vec![0u8; 1 << 20])?;

    let plan = sdk::plan_paths(&PathsOptions::new([&modules]).home(&home))?;
    fs::write(base.join("plan.json"), plan.to_json_pretty())?;
    let options = ApplyOptions::new(base.join("plan.json"))
        .home(&home)
        .receipt_file(base.join("receipt.jsonl"));
    let _ = sdk::apply(&options)?; // the default is a dry run: nothing changed
    assert!(modules.exists());
    let applied = sdk::apply(&options.mode(Mode::Delete))?; // a real run, spelled out
    assert!(!modules.exists());
    Ok(applied.into_receipt())
}

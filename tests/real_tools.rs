//! `disky cleanup` against folders made by the REAL tools (python's `venv`,
//! npm, pnpm, cargo), not by hand-made fixtures: what a tool really leaves
//! must be labelled `rebuilt`, or `unknown` by design (pnpm). Nothing is
//! downloaded: packages come from a tarball made on the spot. A test whose
//! tool is not installed on the machine prints a line and passes.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

struct Work {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Work {
    fn new() -> Work {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for d in ["home", "work", "cache"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        Work { _tmp: tmp, root }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.root.join("work").join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Runs a tool in `cwd` with caches and HOME inside the throwaway folder.
    /// `None` when the tool is not installed.
    fn tool(&self, cwd: &Path, program: &str, args: &[&str]) -> Option<()> {
        let out = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.root.join("home"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("npm_config_cache", self.root.join("cache/npm"))
            .env("npm_config_store_dir", self.root.join("cache/pnpm-store"))
            .env("npm_config_ignore_scripts", "true")
            .env("npm_config_offline", "true")
            .env("npm_config_update_notifier", "false")
            .env("npm_config_audit", "false")
            .env("npm_config_fund", "false")
            .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
            .env("PNPM_HOME", self.root.join("home/pnpm"))
            .env("RUSTUP_HOME", real_home(".rustup", "RUSTUP_HOME"))
            .env("CARGO_HOME", real_home(".cargo", "CARGO_HOME"))
            .env_remove("CARGO_TARGET_DIR")
            .output();
        match out {
            Err(_) => {
                eprintln!("real_tools: {program} is not installed, skipped");
                None
            }
            Ok(o) if !o.status.success() => {
                eprintln!(
                    "real_tools: {program} {args:?} failed here, skipped: {}",
                    String::from_utf8_lossy(&o.stderr)
                );
                None
            }
            Ok(_) => Some(()),
        }
    }

    /// Scans `work/` and returns (rebuilt paths, kept paths), relative.
    fn cleanup(&self) -> (Vec<String>, Vec<String>) {
        let db = self.root.join("snap.db");
        let out = Command::new(disky_bin())
            .arg("scan")
            .arg(self.root.join("work"))
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        assert!(out.status.success(), "scan: {out:?}");
        let out = Command::new(disky_bin())
            .env("HOME", self.root.join("home"))
            .args(["cleanup", "--format", "json", "--snapshot"])
            .arg(&db)
            .output()
            .unwrap();
        assert!(out.status.success(), "cleanup: {out:?}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let rel = |r: &Value| {
            r["path"]
                .as_str()
                .unwrap()
                .rsplit_once("/work/")
                .unwrap()
                .1
                .to_string()
        };
        let names = |key: &str| {
            let mut list: Vec<String> = v[key].as_array().unwrap().iter().map(rel).collect();
            list.sort();
            list
        };
        (names("records"), names("kept"))
    }
}

fn real_home(dir: &str, var: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(dir))
}

/// A package tarball made locally, so no registry is needed.
fn local_package(w: &Work) -> Option<PathBuf> {
    let lib = w.dir("lib");
    fs::write(
        lib.join("package.json"),
        r#"{"name":"mylib","version":"1.0.0","main":"i.js"}"#,
    )
    .unwrap();
    fs::write(lib.join("i.js"), "module.exports = 1\n").unwrap();
    w.tool(&lib, "npm", &["pack", "--silent"])?;
    Some(lib.join("mylib-1.0.0.tgz"))
}

#[test]
fn a_node_modules_made_by_npm_is_rebuilt() {
    let w = Work::new();
    let Some(tgz) = local_package(&w) else { return };
    let app = w.dir("app");
    fs::write(
        app.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();
    if w.tool(&app, "npm", &["install", tgz.to_str().unwrap()])
        .is_none()
    {
        return;
    }
    let (rebuilt, kept) = w.cleanup();
    assert_eq!(rebuilt, ["app/node_modules"], "kept: {kept:?}");
}

#[test]
fn a_node_modules_made_by_pnpm_is_unknown_by_design() {
    let w = Work::new();
    let Some(tgz) = local_package(&w) else { return };
    let app = w.dir("app");
    fs::write(
        app.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();
    if w.tool(&app, "pnpm", &["add", tgz.to_str().unwrap()])
        .is_none()
    {
        return;
    }
    let (rebuilt, kept) = w.cleanup();
    assert!(rebuilt.is_empty(), "{rebuilt:?}");
    assert!(kept.contains(&"app/node_modules".to_string()), "{kept:?}");
}

#[test]
fn a_target_made_by_cargo_is_rebuilt() {
    let w = Work::new();
    let krate = w.dir("hello");
    if w.tool(
        &krate,
        "cargo",
        &["init", "--name", "hello", "--vcs", "none", "-q"],
    )
    .is_none()
    {
        return;
    }
    if w.tool(&krate, "cargo", &["build", "--offline", "-j1"])
        .is_none()
    {
        return;
    }
    let (rebuilt, kept) = w.cleanup();
    assert_eq!(rebuilt, ["hello/target"], "kept: {kept:?}");
}

#[test]
fn a_venv_made_by_python_with_its_requirements_pinned_is_rebuilt() {
    let w = Work::new();
    let proj = w.dir("proj");
    if w.tool(&proj, "python3", &["-m", "venv", ".venv"]).is_none() {
        return;
    }
    // The venv holds only pip; the file lists a pinned package nobody
    // installed, which is fine (it may be installed later).
    fs::write(proj.join("requirements.txt"), "six==1.16.0\n").unwrap();
    let (rebuilt, kept) = w.cleanup();
    assert_eq!(rebuilt, ["proj/.venv"], "kept: {kept:?}");
}

#[test]
fn a_venv_made_by_python_that_gets_a_hand_made_file_is_kept() {
    let w = Work::new();
    let proj = w.dir("proj");
    if w.tool(&proj, "python3", &["-m", "venv", ".venv"]).is_none() {
        return;
    }
    fs::write(proj.join("requirements.txt"), "six==1.16.0\n").unwrap();
    fs::write(proj.join(".venv/bin/deploy.sh"), "#!/bin/sh\n").unwrap();
    let (rebuilt, kept) = w.cleanup();
    assert!(rebuilt.is_empty(), "{rebuilt:?}");
    assert_eq!(kept, ["proj/.venv"]);
}

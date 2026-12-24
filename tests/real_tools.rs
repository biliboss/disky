//! `disky cleanup` against folders made by the REAL tools (python's `venv`,
//! npm, pnpm, cargo), not by hand-made fixtures: what a tool really leaves
//! must be labelled `rebuilt`, or `unknown` by design (pnpm). Nothing is
//! downloaded: packages come from a tarball made on the spot. A test whose
//! tool is not installed on the machine prints a line and passes.

mod common;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn disky_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_disky"))
}

/// The GitHub runners have python3 (with `venv`) and npm; a test that cannot
/// run them in CI must fail. The others (pnpm, uv, cargo …) may be skipped.
const REQUIRED_IN_CI: &[&str] = &["python3", "npm"];

struct Work {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Work {
    fn new() -> Work {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for d in ["home", "work", "cache", "tmp"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        Work { _tmp: tmp, root }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.root.join("work").join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Runs a tool in `cwd` with caches, HOME and the temp folder (node and uv
    /// leave a compile cache and a lock file there) inside the throwaway folder.
    /// `None` when the tool is not installed.
    fn tool(&self, cwd: &Path, program: &str, args: &[&str]) -> Option<()> {
        let out = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("npm_config_cache", self.root.join("cache/npm"))
            .env("npm_config_store_dir", self.root.join("cache/pnpm-store"))
            .env("npm_config_ignore_scripts", "true")
            .env("npm_config_offline", "true")
            .env("npm_config_update_notifier", "false")
            .env("npm_config_audit", "false")
            .env("npm_config_fund", "false")
            .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
            .env("UV_CACHE_DIR", self.root.join("cache/uv"))
            .env("UV_PYTHON_DOWNLOADS", "never")
            .env("UV_NO_CONFIG", "1")
            .env("PNPM_HOME", self.root.join("home/pnpm"))
            .env("RUSTUP_HOME", real_home(".rustup", "RUSTUP_HOME"))
            .env("CARGO_HOME", real_home(".cargo", "CARGO_HOME"))
            .env_remove("CARGO_TARGET_DIR")
            .output();
        match out {
            Err(_) => {
                common::tool_missing(program, REQUIRED_IN_CI, "is not installed");
                None
            }
            Ok(o) if !o.status.success() => {
                common::tool_missing(
                    program,
                    REQUIRED_IN_CI,
                    &format!(
                        "{args:?} failed here: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                );
                None
            }
            Ok(_) => Some(()),
        }
    }

    /// Scans `work/` and returns (rebuilt paths, kept paths), relative.
    fn cleanup(&self) -> (Vec<String>, Vec<String>) {
        let (rebuilt, kept, _) = self.cleanup_with(&[]);
        (rebuilt, kept)
    }

    /// The same with `--apply` or `--apply --reversible`; also returns the
    /// detail of every kept path.
    fn cleanup_with(&self, mode: &[&str]) -> (Vec<String>, Vec<String>, String) {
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
            .args(mode)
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
        let details: Vec<&str> = v["kept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["detail"].as_str().unwrap())
            .collect();
        (names("records"), names("kept"), details.join("\n"))
    }
}

/// Sets every regular file under `dir` to `secs` ago: the environment was
/// made then, and what is changed afterwards is an edit.
fn make_older(dir: &Path, secs: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            make_older(&path, secs);
        } else if meta.is_file() {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
    }
}

const MODES: [(&str, &[&str]); 3] = [
    ("dry-run", &[]),
    ("apply", &["--apply"]),
    ("apply --reversible", &["--apply", "--reversible"]),
];

/// A venv made by python an hour ago, with the requirements file beside it.
fn old_venv(w: &Work) -> Option<PathBuf> {
    let proj = w.dir("proj");
    w.tool(&proj, "python3", &["-m", "venv", ".venv"])?;
    fs::write(proj.join("requirements.txt"), "six==1.16.0\n").unwrap();
    make_older(&proj.join(".venv"), 3600);
    Some(proj)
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
    common::ran("real pnpm: a node_modules made by pnpm is unknown by design");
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

#[test]
fn a_venv_whose_activate_script_was_edited_is_kept_in_every_mode() {
    for script in ["activate", "activate.fish", "activate.csh", "Activate.ps1"] {
        for (label, mode) in MODES {
            let w = Work::new();
            let Some(proj) = old_venv(&w) else { return };
            let path = proj.join(".venv/bin").join(script);
            let mut text = fs::read_to_string(&path).unwrap();
            text.push_str("\nexport API_KEY=abc\n");
            fs::write(&path, text).unwrap();
            let (rebuilt, kept, detail) = w.cleanup_with(mode);
            assert!(rebuilt.is_empty(), "{script} {label}: {rebuilt:?}");
            assert_eq!(kept, ["proj/.venv"], "{script} {label}");
            assert!(
                detail.contains(&format!("bin/{script}")),
                "{script} {label}: {detail}"
            );
            assert!(path.exists(), "{script} {label}: the venv must stay");
        }
    }
}

#[test]
fn a_venv_that_was_not_edited_is_rebuilt_even_when_old() {
    let w = Work::new();
    let Some(proj) = old_venv(&w) else { return };
    let (rebuilt, kept, _) = w.cleanup_with(&["--apply"]);
    assert_eq!(rebuilt, ["proj/.venv"], "kept: {kept:?}");
    assert!(!proj.join(".venv").exists());
}

#[test]
fn a_venv_whose_pip_was_reinstalled_is_not_a_false_unknown() {
    // pip upgrading itself rewrites bin/pip* long after the venv was made.
    let wheel = Path::new("/usr/share/python-wheels/pip-25.1.1-py3-none-any.whl");
    if !wheel.exists() {
        common::skip("real_tools: no pip wheel to reinstall");
        return;
    }
    let w = Work::new();
    let Some(proj) = old_venv(&w) else { return };
    let pip = proj.join(".venv/bin/pip");
    if w.tool(
        &proj,
        pip.to_str().unwrap(),
        &[
            "install",
            "--force-reinstall",
            "--no-deps",
            "--no-index",
            "--no-cache-dir",
            wheel.to_str().unwrap(),
        ],
    )
    .is_none()
    {
        return;
    }
    let (rebuilt, kept, detail) = w.cleanup_with(&[]);
    assert_eq!(rebuilt, ["proj/.venv"], "kept: {kept:?} {detail}");
    // And a hand-added line in the reinstalled launcher is still seen.
    let mut text = fs::read_to_string(&pip).unwrap();
    text.push_str("import os\nos.environ['TOKEN'] = 'x'\n");
    fs::write(&pip, text).unwrap();
    let (rebuilt, _, detail) = w.cleanup_with(&[]);
    assert!(rebuilt.is_empty(), "{detail}");
}

#[test]
fn a_venv_made_by_uv_is_rebuilt_and_its_edited_activate_is_not() {
    let w = Work::new();
    let proj = w.dir("proj");
    fs::write(
        proj.join("pyproject.toml"),
        "[project]\nname = \"proj\"\nversion = \"0.1.0\"\nrequires-python = \">=3.8\"\ndependencies = []\n",
    )
    .unwrap();
    if w.tool(&proj, "uv", &["sync", "--offline"]).is_none() {
        return;
    }
    make_older(&proj.join(".venv"), 3600);
    let (rebuilt, kept, detail) = w.cleanup_with(&[]);
    assert_eq!(rebuilt, ["proj/.venv"], "kept: {kept:?} {detail}");
    let path = proj.join(".venv/bin/activate");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("\nexport API_KEY=abc\n");
    fs::write(&path, text).unwrap();
    let (rebuilt, kept, detail) = w.cleanup_with(&[]);
    assert!(rebuilt.is_empty(), "{detail}");
    assert_eq!(kept, ["proj/.venv"]);
    assert!(detail.contains("bin/activate"), "{detail}");
}

/// `cp -r` gives every file the time of the copy, so an edit made before the
/// copy cannot be told from the environment. Known, documented limit: pinned
/// here so a change of behaviour is noticed.
#[test]
fn a_copied_venv_with_every_time_reset_is_not_told_from_a_clean_one() {
    let w = Work::new();
    let Some(proj) = old_venv(&w) else { return };
    let path = proj.join(".venv/bin/activate");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("\nexport API_KEY=abc\n");
    fs::write(&path, text).unwrap();
    let (rebuilt, _) = w.cleanup();
    assert!(rebuilt.is_empty(), "the edit is seen before the copy");
    let copy = w.dir("copy");
    if w.tool(
        &proj,
        "cp",
        &[
            "-r",
            proj.to_str().unwrap(),
            copy.join("proj").to_str().unwrap(),
        ],
    )
    .is_none()
    {
        return;
    }
    fs::remove_dir_all(&proj).unwrap();
    let (rebuilt, kept) = w.cleanup();
    assert_eq!(
        rebuilt,
        ["copy/proj/.venv"],
        "limit changed (good news, update the docs): kept {kept:?}"
    );
}

//! Integration tests for `lds pack restore <archive> [PATHS]...`.
//!
//! Each test spawns the real `lds` binary (built by Cargo) with `HOME` set to a
//! temporary directory, so no real `config.toml` is read, and checks what a
//! caller would see: the exit status, stdout, and what is on disk afterwards.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// Return the path to the compiled `lds` binary.
fn lds_bin() -> String {
    std::env::var("CARGO_BIN_EXE_lds")
        .unwrap_or_else(|_| format!("{}/../../target/debug/lds", env!("CARGO_MANIFEST_DIR")))
}

/// A scratch area: an empty `HOME` and room for a project, an archive and
/// restore destinations.
struct Sandbox {
    tmp: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().expect("TempDir::new");
        fs::create_dir_all(tmp.path().join("home")).expect("mkdir home");
        Self { tmp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// Run `lds <args>` with `HOME` pointing at the empty home.
    fn lds(&self, args: &[&str]) -> Output {
        Command::new(lds_bin())
            .env("HOME", self.path("home"))
            .env_remove("XDG_CONFIG_HOME")
            .args(args)
            .output()
            .expect("failed to spawn lds binary")
    }

    /// Pack a small project into `a.pack` and return the archive's path.
    fn archive(&self) -> PathBuf {
        let root = self.path("proj");
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("write");
        fs::write(root.join("src/lib.rs"), "// lib\n").expect("write");
        fs::write(root.join("README.md"), "readme\n").expect("write");

        let out = self.path("a.pack");
        let result = self.lds(&["pack", "create", "--root", s(&root), "-o", s(&out)]);
        assert_eq!(code(&result), 0, "{}", stderr(&result));
        out
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exited normally")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

/// Paths of the files under `dir`, relative to it, sorted.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, into: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(&path, base, into);
            } else {
                let rel = path.strip_prefix(base).expect("under base");
                into.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort();
    files
}

/// A path after the archive restores only that file, and the first line says
/// the restore was partial.
#[test]
fn test_restore_with_a_path_writes_only_that_file() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&dest),
        "src/main.rs",
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    assert_eq!(files_under(&dest), ["src/main.rs"]);
    assert_eq!(
        fs::read_to_string(dest.join("src/main.rs")).expect("read"),
        "fn main() {}\n"
    );
    let text = stdout(&result);
    assert!(
        text.starts_with("restored (partial: 1 pattern(s)): "),
        "{text}"
    );
}

/// Paths may come before the options too, and a glob selects by pattern.
#[test]
fn test_restore_accepts_globs_in_any_position() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "src/*.rs",
        "--into",
        s(&dest),
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    assert_eq!(files_under(&dest), ["src/lib.rs", "src/main.rs"]);
}

/// `--dry-run --json` says which patterns it was limited to, and how many
/// entries it would write, and writes nothing.
#[test]
fn test_restore_dry_run_json_shows_the_selection() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&dest),
        "--dry-run",
        "--json",
        "src/main.rs",
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    let json: serde_json::Value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|e| panic!("stdout is one JSON document: {e}\n{}", stdout(&result)));
    assert_eq!(
        json["selection_patterns"],
        serde_json::json!(["src/main.rs"])
    );
    assert_eq!(json["pointers_not_restored"], serde_json::json!([]));
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["entries_written"], 1);
    assert!(!dest.exists(), "a dry run writes nothing");

    // The same restore without paths says it is the whole archive.
    let whole = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&dest),
        "--dry-run",
        "--json",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&whole.stdout).expect("json");
    assert_eq!(json["selection_patterns"], serde_json::json!([]));
}

/// A dry run's text says it is partial.
#[test]
fn test_restore_dry_run_text_says_partial() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&dest),
        "--dry-run",
        "README.md",
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    let text = stdout(&result);
    let first = text.lines().next().expect("a first line");
    assert!(first.starts_with("dry run: restore "), "{first}");
    assert!(first.contains("(partial: 1 pattern(s)"), "{first}");
    assert!(!dest.exists());
}

/// A pattern that matches nothing is a failure (exit 1), names the pattern, and
/// leaves the destination uncreated.
#[test]
fn test_restore_with_an_unmatched_pattern_fails_and_writes_nothing() {
    let sb = Sandbox::new();
    let archive = sb.archive();

    for dry_run in [false, true] {
        let dest = sb.path(if dry_run { "dry" } else { "d" });
        let mut args = vec!["pack", "restore", s(&archive), "--into", s(&dest)];
        if dry_run {
            args.push("--dry-run");
        }
        args.extend(["src/main.rs", "src/missing.rs"]);
        let result = sb.lds(&args);

        assert_eq!(code(&result), 1, "dry_run = {dry_run}: {}", stderr(&result));
        assert!(
            stderr(&result).contains("src/missing.rs"),
            "dry_run = {dry_run}: {}",
            stderr(&result)
        );
        assert!(!dest.exists(), "dry_run = {dry_run}");
    }
}

/// A malformed glob is a failure naming it, not a usage error, and writes
/// nothing.
#[test]
fn test_restore_with_a_bad_glob_fails() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&["pack", "restore", s(&archive), "--into", s(&dest), "src["]);

    assert_eq!(code(&result), 1, "{}", stderr(&result));
    assert!(stderr(&result).contains("src["), "{}", stderr(&result));
    assert!(!dest.exists());
}

/// Without paths nothing changes: the whole archive, and the old first line.
#[test]
fn test_restore_without_paths_is_the_whole_archive() {
    let sb = Sandbox::new();
    let archive = sb.archive();
    let dest = sb.path("d");

    let result = sb.lds(&["pack", "restore", s(&archive), "--into", s(&dest)]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    assert_eq!(
        files_under(&dest),
        ["README.md", "src/lib.rs", "src/main.rs"]
    );
    assert!(
        stdout(&result).starts_with("restored: "),
        "{}",
        stdout(&result)
    );
}

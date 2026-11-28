//! Integration tests for `lds pack ... --json` and `--exit-code`.
//!
//! Each test spawns the real `lds` binary (built by Cargo) with `HOME` set to a
//! temporary directory, so no real `config.toml` is read, and checks what a
//! program calling it would see: the exit status and stdout.
//!
//! The statuses under test: 0 success, 1 failure, 2 usage error (clap's), and
//! 3 — success with items needing attention, which only `--exit-code` asks for.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// A built-in secret name: `create` leaves it out and reports it.
const SECRET_NAME: &str = "credentials.toml";

/// Return the path to the compiled `lds` binary.
fn lds_bin() -> String {
    std::env::var("CARGO_BIN_EXE_lds")
        .unwrap_or_else(|_| format!("{}/../../target/debug/lds", env!("CARGO_MANIFEST_DIR")))
}

/// A scratch area: an empty `HOME` and room for projects and archives.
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

    /// A project holding one source file, and a `credentials.toml` when
    /// `secret` — a built-in secret name, which a pack leaves behind and
    /// reports, so it needs attention.
    fn project(&self, name: &str, secret: bool) -> PathBuf {
        let root = self.path(name);
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("write");
        if secret {
            fs::write(root.join(SECRET_NAME), "placeholder = 1\n").expect("write");
        }
        root
    }

    /// Pack `root` into `<name>.pack` and return the archive's path.
    fn pack(&self, root: &Path, name: &str) -> PathBuf {
        let out = self.path(name);
        let result = self.lds(&[
            "pack",
            "create",
            "--root",
            root.to_str().expect("utf-8"),
            "-o",
            out.to_str().expect("utf-8"),
        ]);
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

/// The default is unchanged: text on stdout and exit 0, even though a secret
/// was left behind.
#[test]
fn test_create_default_is_text_and_exit_0() {
    let sb = Sandbox::new();
    let root = sb.project("proj", true);
    let out = sb.path("a.pack");

    let result = sb.lds(&["pack", "create", "--root", s(&root), "-o", s(&out)]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    let text = stdout(&result);
    assert!(text.starts_with("packed: "), "{text}");
    assert!(text.contains("secrets"), "{text}");
    assert!(out.is_file());
}

/// With `--exit-code`, a pack that left a secret behind is success needing
/// attention: exit 3, and the text output is the same.
#[test]
fn test_create_exit_code_is_3_when_a_secret_was_left_behind() {
    let sb = Sandbox::new();
    let root = sb.project("proj", true);
    let out = sb.path("a.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&out),
        "--exit-code",
    ]);

    assert_eq!(code(&result), 3, "{}", stderr(&result));
    assert!(stdout(&result).starts_with("packed: "));
    assert!(
        out.is_file(),
        "attention is not failure: the archive exists"
    );
}

/// A project with nothing to look at exits 0 even with `--exit-code`.
#[test]
fn test_create_exit_code_is_0_when_nothing_needs_attention() {
    let sb = Sandbox::new();
    let root = sb.project("clean", false);
    let out = sb.path("clean.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&out),
        "--exit-code",
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
}

/// `--json` prints one JSON document and nothing else, with the flag a program
/// branches on and the list behind it.
#[test]
fn test_create_json_is_one_document_with_needs_attention() {
    let sb = Sandbox::new();
    let root = sb.project("proj", true);
    let out = sb.path("a.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&out),
        "--json",
    ]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    // The whole of stdout is the document: nothing before it, nothing after.
    let json: serde_json::Value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {}", stdout(&result)));
    assert_eq!(json["needs_attention"], true);
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["attention"][0]["kind"], "secret_not_carried");
    assert_eq!(json["attention"][0]["path"], SECRET_NAME);
    assert_eq!(json["out_path"], s(&out));
}

/// `--json` and `--exit-code` together: the document, then the status.
#[test]
fn test_create_json_with_exit_code() {
    let sb = Sandbox::new();
    let root = sb.project("proj", true);
    let out = sb.path("a.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&out),
        "--json",
        "--exit-code",
    ]);

    assert_eq!(code(&result), 3);
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).expect("one document");
    assert_eq!(json["needs_attention"], true);
}

/// A verified archive is a success, and verification does not count the secret
/// the pack left behind as its own business.
#[test]
fn test_verify_exit_code_is_0_for_an_intact_archive() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("proj", true), "a.pack");

    let result = sb.lds(&["pack", "verify", s(&archive), "--exit-code"]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
    assert!(
        stdout(&result).contains("verified: "),
        "{}",
        stdout(&result)
    );

    let json = sb.lds(&["pack", "verify", s(&archive), "--json"]);
    assert_eq!(code(&json), 0);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one document");
    assert_eq!(doc["status"], "verified");
    assert_eq!(doc["needs_attention"], false);
}

/// Inspect reads only the manifest unless asked, so by default the secret shows
/// in the output and the status stays 0; `--exit-code` calls it out.
#[test]
fn test_inspect_exit_code_is_3_for_an_archive_with_a_secret() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("proj", true), "a.pack");

    let plain = sb.lds(&["pack", "inspect", s(&archive)]);
    assert_eq!(code(&plain), 0, "{}", stderr(&plain));
    assert!(stdout(&plain).contains("integrity   not checked"));

    let flagged = sb.lds(&["pack", "inspect", s(&archive), "--exit-code"]);
    assert_eq!(code(&flagged), 3, "{}", stderr(&flagged));
    // Same text as without the flag: `--files` was not given, so no list.
    assert_eq!(stdout(&flagged), stdout(&plain));
    assert!(!stdout(&flagged).contains("src/main.rs"));
}

/// An inspect with nothing to look at exits 0 even with `--exit-code`.
#[test]
fn test_inspect_exit_code_is_0_for_a_clean_archive() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("clean", false), "clean.pack");

    let result = sb.lds(&["pack", "inspect", s(&archive), "--exit-code"]);

    assert_eq!(code(&result), 0, "{}", stderr(&result));
}

/// `inspect --json` says it read the manifest only, and what that leaves open;
/// with `--exit-code` it reads the trailer too.
#[test]
fn test_inspect_json_says_what_it_read() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("proj", true), "a.pack");

    let head = sb.lds(&["pack", "inspect", s(&archive), "--json"]);
    assert_eq!(code(&head), 0, "{}", stderr(&head));
    let doc: serde_json::Value = serde_json::from_slice(&head.stdout).expect("one document");
    assert_eq!(doc["trailer"], "not_read");
    assert_eq!(doc["attention_complete"], false);
    assert_eq!(doc["needs_attention"], true);
    assert!(doc.get("files").is_none());

    let whole = sb.lds(&["pack", "inspect", s(&archive), "--json", "--exit-code"]);
    assert_eq!(code(&whole), 3);
    let doc: serde_json::Value = serde_json::from_slice(&whole.stdout).expect("one document");
    assert_eq!(doc["trailer"], "read");
    assert_eq!(doc["attention_complete"], true);
    assert!(
        doc.get("files").is_none(),
        "the list was not asked for: {doc}"
    );
}

/// Restore: the secret that was not carried makes it attention; `--json` is the
/// same document the MCP tool returns.
#[test]
fn test_restore_exit_code_and_json() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("proj", true), "a.pack");
    let dest = sb.path("restored");

    let result = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&dest),
        "--json",
        "--exit-code",
    ]);

    assert_eq!(code(&result), 3, "{}", stderr(&result));
    let doc: serde_json::Value = serde_json::from_slice(&result.stdout).expect("one document");
    assert_eq!(doc["needs_attention"], true);
    assert_eq!(doc["secrets_not_carried"][0]["path"], SECRET_NAME);
    assert!(dest.join("src/main.rs").is_file());

    // The same restore of a clean archive is a plain success.
    let clean = sb.pack(&sb.project("clean", false), "clean.pack");
    let result = sb.lds(&[
        "pack",
        "restore",
        s(&clean),
        "--into",
        s(&sb.path("restored-clean")),
        "--exit-code",
    ]);
    assert_eq!(code(&result), 0, "{}", stderr(&result));
}

/// A damaged archive fails verification: exit 1, with or without the flag, and
/// with `--json` the verdict is still on stdout.
#[test]
fn test_verify_of_a_truncated_archive_exits_1() {
    let sb = Sandbox::new();
    let archive = sb.pack(&sb.project("proj", true), "a.pack");
    let bytes = fs::read(&archive).expect("read");
    fs::write(&archive, &bytes[..bytes.len() / 2]).expect("truncate");

    let plain = sb.lds(&["pack", "verify", s(&archive)]);
    assert_eq!(code(&plain), 1, "{}", stdout(&plain));
    assert!(stdout(&plain).contains("FAILED"), "{}", stdout(&plain));

    let flagged = sb.lds(&["pack", "verify", s(&archive), "--exit-code"]);
    assert_eq!(code(&flagged), 1);

    let json = sb.lds(&["pack", "verify", s(&archive), "--json"]);
    assert_eq!(code(&json), 1);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one document");
    assert_eq!(doc["status"], "failed");
}

/// One tar entry (a ustar header, the body, padding to a block), written by hand.
fn tar_entry(name: &str, body: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].copy_from_slice(b"        ");
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let mut out = header.to_vec();
    out.extend_from_slice(body);
    out.resize(out.len().next_multiple_of(512), 0);
    out
}

/// A zstd frame holding `data` in one uncompressed block.
///
/// Valid zstd, and enough to hand-build a small archive without a compressor:
/// a single-segment frame whose two-byte content size says how much follows.
fn zstd_stored(data: &[u8]) -> Vec<u8> {
    let len = data.len();
    assert!(
        (256..=65_791).contains(&len),
        "size outside the 2-byte form"
    );
    let mut out = vec![0x28, 0xB5, 0x2F, 0xFD, 0x60];
    out.extend_from_slice(&u16::try_from(len - 256).expect("fits").to_le_bytes());
    // Block header: last block, raw type, size.
    out.extend_from_slice(&u32::try_from((len << 3) | 1).expect("fits").to_le_bytes()[..3]);
    out.extend_from_slice(data);
    out
}

/// An archive with a clean manifest, one file and a `pack.trailer.toml` that is
/// not a trailer. Nothing else about it needs attention.
fn archive_with_garbled_trailer(path: &Path) {
    archive_with_trailer(path, b"this is { not a trailer");
}

/// An archive with a clean manifest, one file and `trailer` as its trailer.
fn archive_with_trailer(path: &Path, trailer: &[u8]) {
    let manifest = "\
format_version = 2
created_at = \"2026-08-10T00:00:00Z\"
source_root = \"/tmp/proj\"
project_name = \"proj\"
lds_version = \"0.25.0\"

[stats]
file_count = 1
symlink_count = 0
total_bytes = 1
";
    let mut tar = Vec::new();
    tar.extend(tar_entry("pack.toml", manifest.as_bytes()));
    tar.extend(tar_entry("payload/a.txt", b"a"));
    tar.extend(tar_entry("pack.trailer.toml", trailer));
    tar.extend([0u8; 1024]);
    fs::write(path, zstd_stored(&tar)).expect("write archive");
}

/// A trailer that says what was written and, after it, `changed` records.
fn trailer_with_changes(changed: &str) -> Vec<u8> {
    format!(
        "manifest_sha256 = \"00\"\n\n[written]\nfile_count = 1\nsymlink_count = 0\ntotal_bytes = 1\n\n{changed}"
    )
    .into_bytes()
}

const GREW: &str = "[[changed_during_pack]]\npath = \"a.txt\"\nchanges = [{ change = \"grew\", truncated_bytes = 1 }]\n\n";
const SAVED: &str = "[[changed_during_pack]]\npath = \"saved.txt\"\nchanges = [{ change = \"replaced_since_scan\" }]\n";

/// A file that changed while it was packed is something to look at in every
/// reader that reads the trailer — inspect (only when asked to read it, as with
/// `--exit-code`), restore — and a plain head-only inspect does not pretend to
/// know. A file whose only change is that it was saved over after the scan is
/// in the JSON list but is not an item, in the text, or in the exit code.
#[test]
fn test_changed_during_pack_is_reported_and_replaced_since_scan_is_not_attention() {
    let sb = Sandbox::new();
    let changed = sb.path("changed.pack");
    archive_with_trailer(&changed, &trailer_with_changes(&format!("{GREW}{SAVED}")));

    // The head alone says nothing about the trailer.
    let plain = sb.lds(&["pack", "inspect", s(&changed)]);
    assert_eq!(code(&plain), 0, "{}", stderr(&plain));
    assert!(
        !stdout(&plain).contains("changed while"),
        "{}",
        stdout(&plain)
    );

    let flagged = sb.lds(&["pack", "inspect", s(&changed), "--exit-code"]);
    assert_eq!(code(&flagged), 3, "{}", stderr(&flagged));
    let text = stdout(&flagged);
    assert!(
        text.contains(
            "\nchanged while being packed (packed as read):\n  a.txt  (grew while being read"
        ),
        "{text}"
    );
    assert!(
        !text.contains("saved.txt"),
        "not an item, so not in the text: {text}"
    );

    let json = sb.lds(&["pack", "inspect", s(&changed), "--json", "--exit-code"]);
    assert_eq!(code(&json), 3);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one document");
    assert_eq!(doc["needs_attention"], true);
    assert_eq!(
        doc["changed_during_pack"].as_array().expect("list").len(),
        2
    );
    assert_eq!(doc["changed_during_pack"][0]["path"], "a.txt");
    assert_eq!(
        doc["changed_during_pack"][0]["changes"][0],
        serde_json::json!({"change": "grew", "truncated_bytes": 1})
    );
    assert_eq!(doc["attention"].as_array().expect("list").len(), 1);
    assert_eq!(doc["attention"][0]["kind"], "changed_during_pack");
    assert_eq!(doc["attention"][0]["path"], "a.txt");

    let restored = sb.lds(&[
        "pack",
        "restore",
        s(&changed),
        "--into",
        s(&sb.path("restored")),
        "--exit-code",
    ]);
    assert_eq!(code(&restored), 3, "{}", stderr(&restored));
    assert!(
        stdout(&restored).contains(
            "  1 file(s) changed while the pack was being made (packed as read):\n    a.txt  (grew while being read"
        ),
        "{}",
        stdout(&restored)
    );

    // Only a rename-save: recorded, nothing to look at.
    let saved = sb.path("saved.pack");
    archive_with_trailer(&saved, &trailer_with_changes(SAVED));
    let quiet = sb.lds(&["pack", "inspect", s(&saved), "--json", "--exit-code"]);
    assert_eq!(code(&quiet), 0, "{}", stderr(&quiet));
    let doc: serde_json::Value = serde_json::from_slice(&quiet.stdout).expect("one document");
    assert_eq!(doc["needs_attention"], false);
    assert_eq!(doc["attention"], serde_json::json!([]));
    assert_eq!(
        doc["changed_during_pack"],
        serde_json::json!([{"path": "saved.txt", "changes": [{"change": "replaced_since_scan"}]}])
    );
    let text = sb.lds(&["pack", "inspect", s(&saved), "--exit-code"]);
    assert_eq!(code(&text), 0);
    assert!(
        !stdout(&text).contains("changed while"),
        "{}",
        stdout(&text)
    );
}

/// A trailer that is there and broken is not a clean archive: plain `inspect`
/// does not look, `inspect --exit-code` reads it and calls it out with 3, and
/// `--json` says `unreadable`. `verify` fails it.
#[test]
fn test_inspect_exit_code_is_3_for_a_garbled_trailer() {
    let sb = Sandbox::new();
    let archive = sb.path("broken.pack");
    archive_with_garbled_trailer(&archive);

    let plain = sb.lds(&["pack", "inspect", s(&archive)]);
    assert_eq!(code(&plain), 0, "{}", stderr(&plain));

    let flagged = sb.lds(&["pack", "inspect", s(&archive), "--exit-code"]);
    assert_eq!(code(&flagged), 3, "{}", stderr(&flagged));
    assert!(
        stdout(&flagged).contains("trailer could not be read"),
        "{}",
        stdout(&flagged)
    );

    let json = sb.lds(&["pack", "inspect", s(&archive), "--json", "--exit-code"]);
    assert_eq!(code(&json), 3);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one document");
    assert_eq!(doc["trailer"], "unreadable");
    assert_eq!(doc["attention_complete"], true);
    assert_eq!(doc["attention"][0]["kind"], "trailer_unreadable");

    let restored = sb.lds(&[
        "pack",
        "restore",
        s(&archive),
        "--into",
        s(&sb.path("restored")),
        "--exit-code",
    ]);
    assert_eq!(code(&restored), 3, "{}", stderr(&restored));
    assert!(sb.path("restored/a.txt").is_file());

    let verify = sb.lds(&["pack", "verify", s(&archive)]);
    assert_eq!(code(&verify), 1, "{}", stdout(&verify));
}

/// A command that cannot work is a failure whatever the flags say.
#[test]
fn test_missing_archive_exits_1() {
    let sb = Sandbox::new();

    let result = sb.lds(&["pack", "verify", s(&sb.path("nope.pack")), "--exit-code"]);

    assert_eq!(code(&result), 1);
    assert!(stdout(&result).is_empty());
}

/// A flag that does not exist is clap's usage error, 2.
#[test]
fn test_bad_flag_exits_2() {
    let sb = Sandbox::new();

    for args in [
        &["pack", "create", "--no-such-flag"][..],
        &["pack", "verify", "a.pack", "--exit-code=maybe"][..],
    ] {
        let result = sb.lds(args);
        assert_eq!(code(&result), 2, "{args:?}: {}", stderr(&result));
    }
}

/// `--secret-glob` applies to that run only: the file is left out and
/// reported, the rule is recorded, and a later run without the flag carries it.
#[test]
fn test_secret_glob_applies_to_one_run_only() {
    let sb = Sandbox::new();
    let root = sb.project("proj", false);
    fs::write(root.join("keys.vault"), "v\n").expect("write");
    let a = sb.path("a.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&a),
        "--secret-glob",
        "*.vault",
        "--json",
    ]);
    assert_eq!(code(&result), 0, "{}", stderr(&result));
    let json: serde_json::Value = serde_json::from_str(&stdout(&result)).expect("json");
    assert!(
        json["skipped_secret"]
            .as_array()
            .expect("array")
            .iter()
            .any(|e| e["path"] == "keys.vault"),
        "{json}"
    );
    assert_eq!(
        json["command_line_rules"]["secret_globs"],
        serde_json::json!(["*.vault"])
    );
    assert_eq!(json["command_line_rules"]["keep"], serde_json::json!([]));
    assert!(
        !packed_files(&sb, &a)
            .iter()
            .any(|p| p.ends_with("keys.vault"))
    );

    let b = sb.pack(&root, "b.pack");
    assert!(
        packed_files(&sb, &b)
            .iter()
            .any(|p| p.ends_with("keys.vault"))
    );
    let inspect = sb.lds(&["pack", "inspect", s(&b), "--json"]);
    let json: serde_json::Value = serde_json::from_str(&stdout(&inspect)).expect("json");
    assert_eq!(
        json["command_line_rules"]["secret_globs"],
        serde_json::json!([])
    );
}

/// `--cache-dir` drops a directory for that run, and the text says why.
#[test]
fn test_cache_dir_flag_drops_directory_and_notes_it() {
    let sb = Sandbox::new();
    let root = sb.project("proj", false);
    fs::create_dir_all(root.join("dist")).expect("mkdir");
    fs::write(root.join("dist/out.js"), "x\n").expect("write");
    let a = sb.path("a.pack");

    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&a),
        "--cache-dir",
        "dist",
    ]);
    assert_eq!(code(&result), 0, "{}", stderr(&result));
    let text = stdout(&result);
    assert!(
        text.contains("  (with rules from the command line)"),
        "{text}"
    );
    assert!(!text.contains("config.toml"), "{text}");
    assert!(!packed_files(&sb, &a).iter().any(|p| p.contains("dist/")));

    let plain = sb.pack(&root, "b.pack");
    assert!(
        packed_files(&sb, &plain)
            .iter()
            .any(|p| p.ends_with("dist/out.js"))
    );
}

/// Every path in the payload, from `inspect --json --files`.
fn packed_files(sb: &Sandbox, archive: &Path) -> Vec<String> {
    let result = sb.lds(&["pack", "inspect", s(archive), "--files", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&stdout(&result)).expect("json");
    json["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|v| v.as_str().expect("str").to_string())
        .collect()
}

/// A malformed command-line glob fails the run and names itself.
#[test]
fn test_bad_command_line_glob_fails() {
    let sb = Sandbox::new();
    let root = sb.project("proj", false);
    let result = sb.lds(&[
        "pack",
        "create",
        "--root",
        s(&root),
        "-o",
        s(&sb.path("a.pack")),
        "--secret-glob",
        "bad[",
    ]);
    assert_eq!(code(&result), 1);
    assert!(
        format!("{:?}", stderr(&result)).contains("bad["),
        "{}",
        stderr(&result)
    );
}

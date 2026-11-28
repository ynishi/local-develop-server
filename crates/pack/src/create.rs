//! Archive creation: classify the project, then write `pack.toml` followed by
//! the payload into a zstd-compressed tar stream.
//!
//! The `.git` directory is copied wholesale rather than converted to a
//! `git bundle`. A bundle is built from an explicit set of refs, so everything
//! outside that set — stashes, the reflog, dangling objects a rebase left
//! behind — silently does not make the trip. Copying the directory removes the
//! question entirely: whatever git had, the pack has.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::PackError;
use crate::manifest::{DigestAlgorithm, MANIFEST_NAME, Manifest, PACK_FORMAT_VERSION, Stats};
use crate::rules::PackRules;
use crate::scan::{self, Entry, EntryKind, Scan};
use crate::trailer::{self, TRAILER_NAME, Trailer, TrailerEntry};

/// Directory prefix under which payload entries are stored inside the archive.
///
/// Keeping the payload under its own prefix means a project that happens to
/// contain a top-level `pack.toml` cannot collide with the manifest.
pub const PAYLOAD_PREFIX: &str = "payload";

/// Default zstd compression level.
///
/// Level 3 is zstd's own default and sits at the knee of the curve: most of the
/// ratio, a small fraction of the time of the high levels. A pack is dominated
/// by already-compressed git objects, so spending longer buys little.
pub const DEFAULT_COMPRESSION_LEVEL: i32 = 3;

/// Inputs for [`create`].
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// Project root to pack.
    pub root: PathBuf,
    /// Destination archive path.
    pub out: PathBuf,
    /// Version string recorded in the manifest.
    pub lds_version: String,
    /// zstd compression level.
    pub compression_level: i32,
    /// Which names count as secrets and caches.
    pub rules: PackRules,
    /// Classify and build the manifest, but write no archive.
    ///
    /// The point of a dry run is to answer "what would travel, and what would
    /// be left behind?" — particularly after editing `[pack]` in config —
    /// without producing a file that then has to be cleaned up.
    pub dry_run: bool,
}

impl CreateOptions {
    /// Build options with the default compression level and rules.
    pub fn new(root: impl Into<PathBuf>, out: impl Into<PathBuf>, lds_version: &str) -> Self {
        Self {
            root: root.into(),
            out: out.into(),
            lds_version: lds_version.to_string(),
            compression_level: DEFAULT_COMPRESSION_LEVEL,
            rules: PackRules::default(),
            dry_run: false,
        }
    }
}

/// What [`create`] produced.
#[derive(Debug, Clone)]
pub struct CreateReport {
    /// Manifest embedded in the archive (or that would have been, on a dry run).
    pub manifest: Manifest,
    /// Path of the written archive, or where one would have been written.
    pub out_path: PathBuf,
    /// Size of the archive on disk, after compression. `0` on a dry run.
    pub compressed_bytes: u64,
    /// Whether this was a dry run, in which case nothing was written.
    pub dry_run: bool,
}

/// Pack a project root into a single archive.
///
/// # Arguments
///
/// * `opts` — Source root, destination path, and compression level.
///
/// # Returns
///
/// A [`CreateReport`] carrying the manifest — including everything that was
/// deliberately skipped — so the caller can report it without re-reading the
/// archive.
///
/// # Errors
///
/// - [`PackError::NotADirectory`] if the root is not a directory.
/// - [`PackError::Io`] on any read or write failure.
/// - [`PackError::ManifestSerialize`] if the manifest cannot be serialized.
pub fn create(opts: &CreateOptions) -> Result<CreateReport, PackError> {
    let root = canonical_or_self(&opts.root);
    let scanned = scan::scan_with(&root, &opts.rules)?;

    let manifest = build_manifest(&root, &scanned, &opts.lds_version);
    let manifest_toml = manifest.to_toml()?;

    if opts.dry_run {
        // Everything the caller needs to decide is in the manifest; stop
        // before the first byte is written.
        return Ok(CreateReport {
            manifest,
            out_path: opts.out.clone(),
            compressed_bytes: 0,
            dry_run: true,
        });
    }

    let out_dir = match opts.out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&out_dir)?;

    // The archive is written beside its destination under another name and
    // renamed into place only once it is complete. A failure part way through
    // would otherwise leave a file at the output path whose head — the
    // manifest, the one part `inspect` reads — is intact, so it would pass for
    // a good archive; and an archive that was already there would have been
    // truncated before the first new byte was written. Rename within one
    // directory is atomic, so the output path holds either the old archive or
    // the complete new one, never something in between.
    let staging = staging_file(&out_dir, &opts.out)?;
    if let Err(e) = write_archive(
        staging.as_file(),
        opts.compression_level,
        &manifest_toml,
        &scanned,
    ) {
        discard(staging);
        return Err(e);
    }
    let compressed_bytes = match staging.as_file().metadata() {
        Ok(meta) => meta.len(),
        Err(e) => {
            discard(staging);
            return Err(e.into());
        }
    };
    // On failure the error hands the staging file back, and dropping it there
    // removes it; nothing has reached the output path.
    staging
        .persist(&opts.out)
        .map_err(|e| PackError::Io(e.error))?;

    Ok(CreateReport {
        manifest,
        out_path: opts.out.clone(),
        compressed_bytes,
        dry_run: false,
    })
}

/// Open the file the archive is written to before it is renamed into place.
///
/// It sits in the destination's own directory, because only a rename within
/// one filesystem is atomic. The name is hidden and ends in `.partial`, so a
/// file left behind by a killed process is recognizable for what it is.
fn staging_file(dir: &Path, out: &Path) -> Result<tempfile::NamedTempFile, PackError> {
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "pack".to_string());
    let prefix = format!(".{name}.");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(".partial");
    // A temporary file is owner-only by default. The archive used to be made
    // with `File::create`, which leaves the mode to the umask; asking for the
    // same 0o666 keeps it that way, since the umask still applies.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    Ok(builder.tempfile_in(dir)?)
}

/// Remove a staging file after a failed run.
///
/// The error that stopped the run is the one the caller needs; failing to
/// remove the leftover is reported beside it rather than in its place.
fn discard(staging: tempfile::NamedTempFile) {
    let path = staging.path().to_path_buf();
    if let Err(e) = staging.close() {
        tracing::warn!("could not remove partial archive {}: {e}", path.display());
    }
}

/// Write the manifest, the payload and the integrity trailer into `file`, and
/// flush it to disk.
fn write_archive(
    file: &File,
    compression_level: i32,
    manifest_toml: &str,
    scanned: &Scan,
) -> Result<(), PackError> {
    let mut encoder = zstd::stream::Encoder::new(file, compression_level)?;
    // The frame's own content checksum. It costs four bytes, any standard zstd
    // reader (including the one in v0.24.1) accepts it, and it lets the
    // decompressor itself notice a flipped bit or a missing final block —
    // independent of the hashes in the trailer.
    encoder.include_checksum(true)?;
    let mut builder = tar::Builder::new(encoder);
    // Symlinks are stored as links. Following them would pull whole unrelated
    // trees into the archive along with whatever they happen to contain.
    builder.follow_symlinks(false);

    write_manifest_entry(&mut builder, manifest_toml)?;
    let mut written = Written::default();
    for entry in &scanned.entries {
        write_entry(&mut builder, entry, &mut written)?;
    }
    // Last, so its presence says the payload before it is all there. The
    // manifest's hash is taken from the very text that was written above.
    let trailer = Trailer {
        manifest_sha256: trailer::sha256_hex(manifest_toml.as_bytes()),
        entries: written.entries,
        written: written.stats,
    };
    write_trailer_entry(&mut builder, &trailer.to_toml()?)?;

    let encoder = builder.into_inner()?;
    let mut file = encoder.finish()?;
    file.flush()?;
    // The rename that follows makes the archive visible; the bytes have to be
    // on disk first, or a crash right after could expose an empty file.
    file.sync_all()?;
    Ok(())
}

/// Assemble the manifest from a completed scan.
fn build_manifest(root: &Path, scanned: &Scan, lds_version: &str) -> Manifest {
    let project_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());

    Manifest {
        format_version: PACK_FORMAT_VERSION,
        created_at: chrono::Utc::now().to_rfc3339(),
        source_root: root.to_string_lossy().into_owned(),
        project_name,
        lds_version: lds_version.to_string(),
        digest: Some(DigestAlgorithm::Sha256),
        stats: Stats {
            file_count: scanned.file_count(),
            symlink_count: scanned.symlink_count(),
            total_bytes: scanned.total_bytes(),
        },
        no_link_report_applied: scanned.no_link_report_applied.clone(),
        kept_over_secret: scanned.kept_over_secret.clone(),
        skipped_noise: scanned.skipped_noise.clone(),
        skipped_cache: scanned.skipped_cache.clone(),
        skipped_secret: scanned.skipped_secret.clone(),
        symlinks: scanned.symlinks.clone(),
        worktrees: scanned.worktrees.clone(),
        worktree_of: scanned.worktree_of.clone(),
    }
}

/// Write `pack.toml` as the archive's first entry so it can be read without
/// decompressing the payload.
fn write_manifest_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    manifest_toml: &str,
) -> Result<(), PackError> {
    write_text_entry(builder, MANIFEST_NAME, manifest_toml)
}

/// Write the integrity trailer as the archive's last entry.
fn write_trailer_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    trailer_toml: &str,
) -> Result<(), PackError> {
    write_text_entry(builder, TRAILER_NAME, trailer_toml)
}

/// Write a small generated text file as a regular entry named `name`.
///
/// The manifest and the trailer share one header style, so a reader treats them
/// alike and neither looks like payload.
fn write_text_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    text: &str,
) -> Result<(), PackError> {
    let bytes = text.as_bytes();
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(now_epoch_secs());
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

/// What has been written into the payload so far, for the trailer.
#[derive(Default)]
struct Written {
    /// One record per payload entry, in write order.
    entries: Vec<TrailerEntry>,
    /// Counts of what actually went into the archive.
    stats: Stats,
}

/// Write one scanned entry into the archive under the payload prefix, and
/// record it in `written`.
///
/// Only an entry that was really written is recorded: a file that vanished
/// before it could be opened is skipped here and is therefore absent from the
/// trailer too, so the trailer describes the archive and not the scan.
fn write_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    entry: &Entry,
    written: &mut Written,
) -> Result<(), PackError> {
    let archive_path = format!("{PAYLOAD_PREFIX}/{}", entry.rel);

    match entry.kind {
        EntryKind::Dir => {
            builder.append_dir(&archive_path, &entry.abs)?;
            written.entries.push(TrailerEntry::Dir {
                path: entry.rel.clone(),
            });
        }
        EntryKind::File => {
            // A file can vanish between the scan and the write (a build running
            // in parallel, an editor swapping a temp file). Skip it rather than
            // abandoning the whole pack.
            let file = match File::open(&entry.abs) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    tracing::warn!("file vanished during pack, skipping: {}", entry.rel);
                    return Ok(());
                }
                Err(e) => return Err(PackError::Io(e)),
            };
            // `append_file` would take the size from here and then copy until
            // the file ended, so a file that shrank or grew in between made the
            // header and the body disagree and corrupted every entry after it.
            // The size is fixed once, from the open file, and the reader below
            // delivers exactly that many bytes whatever the file does next.
            let meta = file.metadata()?;
            let mut header = tar::Header::new_gnu();
            // `Complete` is the mode `append_file` uses.
            header.set_metadata(&meta);
            let mut reader = ExactReader::new(file, meta.len());
            builder.append_data(&mut header, &archive_path, &mut reader)?;

            if reader.padded_bytes() > 0 {
                tracing::warn!(
                    "file shrank while it was being packed, {} byte(s) zero-filled: {}",
                    reader.padded_bytes(),
                    entry.rel
                );
            }
            if reader.truncated_bytes() > 0 {
                tracing::warn!(
                    "file grew while it was being packed, content past {} byte(s) left out: {}",
                    meta.len(),
                    entry.rel
                );
            }
            written.stats.file_count += 1;
            written.stats.total_bytes += meta.len();
            written.entries.push(TrailerEntry::File {
                path: entry.rel.clone(),
                sha256: reader.sha256_hex(),
            });
        }
        EntryKind::Symlink => {
            let target = std::fs::read_link(&entry.abs)?;
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_mtime(now_epoch_secs());
            header.set_entry_type(tar::EntryType::Symlink);
            builder.append_link(&mut header, &archive_path, &target)?;
            written.stats.symlink_count += 1;
            written.entries.push(TrailerEntry::Symlink {
                path: entry.rel.clone(),
                target: target.to_string_lossy().into_owned(),
            });
        }
    }

    Ok(())
}

/// A reader that yields exactly `size` bytes of its source, hashing what it
/// yields.
///
/// A tar entry states its length in the header before the body is written, but
/// a file on a live system keeps changing while it is read. This reader makes
/// the body match the header whatever happens: a source that ends early is
/// padded with zeroes up to `size`, and one that has more is cut off at `size`.
/// Both are counted rather than hidden, because zero-filling is a lie about
/// the file's content that a caller is entitled to hear about.
///
/// The hash covers the bytes *as delivered*, padding included, so it is the
/// digest of what the archive holds — which is what verification can check.
struct ExactReader<R> {
    inner: R,
    /// Bytes the header promised.
    size: u64,
    /// Bytes delivered so far, padding included.
    delivered: u64,
    hasher: Sha256,
    /// The source ended before `size`; everything after is zeroes.
    source_ended: bool,
    padded: u64,
    /// Whether the source has been probed for data past `size` yet.
    probed: bool,
    truncated: u64,
}

impl<R: Read> ExactReader<R> {
    fn new(inner: R, size: u64) -> Self {
        Self {
            inner,
            size,
            delivered: 0,
            hasher: Sha256::new(),
            source_ended: false,
            padded: 0,
            probed: false,
            truncated: 0,
        }
    }

    /// Bytes of zero padding added because the source ended early.
    fn padded_bytes(&self) -> u64 {
        self.padded
    }

    /// Bytes left out because the source had more than `size`.
    ///
    /// This is a lower bound: once one extra byte is seen the rest is not read
    /// (a growing log could be read forever), so it is `1` for any amount of
    /// excess.
    fn truncated_bytes(&self) -> u64 {
        self.truncated
    }

    /// Lowercase hex SHA-256 of everything delivered. Meaningful once the
    /// reader has been read to its end.
    fn sha256_hex(&self) -> String {
        trailer::hex_lower(&self.hasher.clone().finalize())
    }

    /// After `size` bytes, look for one more so growth is noticed.
    fn probe_excess(&mut self) -> io::Result<()> {
        if self.probed || self.source_ended {
            return Ok(());
        }
        self.probed = true;
        let mut one = [0u8; 1];
        loop {
            match self.inner.read(&mut one) {
                Ok(n) => {
                    self.truncated = n as u64;
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl<R: Read> Read for ExactReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.delivered >= self.size {
            self.probe_excess()?;
            return Ok(0);
        }
        let remaining = self.size - self.delivered;
        let want = usize::try_from(remaining).map_or(buf.len(), |r| r.min(buf.len()));
        let buf = &mut buf[..want];
        if buf.is_empty() {
            return Ok(0);
        }

        let n = if self.source_ended {
            0
        } else {
            self.inner.read(buf)?
        };
        let n = if n == 0 {
            // The file ended before the header's size. Pad rather than stop
            // short: a short body is what corrupted archives before.
            self.source_ended = true;
            buf.fill(0);
            self.padded += buf.len() as u64;
            buf.len()
        } else {
            n
        };
        self.hasher.update(&buf[..n]);
        self.delivered += n as u64;
        Ok(n)
    }
}

/// Seconds since the Unix epoch, saturating at 0 before it.
fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Canonicalize a path, falling back to the input when it cannot be resolved.
fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect;
    use std::fs;
    use tempfile::TempDir;

    fn touch(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(path, body).expect("write");
    }

    fn sample_project(root: &Path) {
        touch(&root.join("src/main.rs"), "fn main() {}");
        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        touch(&root.join("workspace/journal.md"), "# journal\n");
        touch(&root.join(".env"), "SECRET=1\n");
        touch(&root.join("target/debug/app"), "binary");
    }

    /// A created pack exists, is non-empty, and its manifest is readable
    /// without unpacking the payload.
    #[test]
    fn test_create_writes_readable_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        sample_project(&root);

        let out = dir.path().join("out/proj.pack");
        let report = create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        assert!(out.is_file(), "archive should exist");
        assert!(report.compressed_bytes > 0);
        assert_eq!(report.manifest.project_name, "proj");
        assert_eq!(report.manifest.format_version, PACK_FORMAT_VERSION);

        let read_back = inspect::inspect(&out).expect("inspect");
        assert_eq!(read_back.project_name, "proj");
        assert_eq!(read_back.stats.file_count, report.manifest.stats.file_count);
    }

    /// Secrets are reported in the manifest and absent from the payload.
    #[test]
    fn test_create_reports_but_omits_secrets() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        sample_project(&root);

        let out = dir.path().join("proj.pack");
        let report = create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        assert!(
            report
                .manifest
                .skipped_secret
                .iter()
                .any(|s| s.path == ".env"),
            "secret must be reported"
        );

        let names = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(
            !names.iter().any(|n| n == ".env"),
            "secret must not be in the payload"
        );
        assert!(names.iter().any(|n| n == "src/main.rs"));
        assert!(names.iter().any(|n| n == ".git/HEAD"));
        assert!(!names.iter().any(|n| n.starts_with("target/")));
    }

    /// The destination's parent directory is created when absent.
    #[test]
    fn test_create_makes_parent_directory() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");

        let out = dir.path().join("deeply/nested/proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");
        assert!(out.is_file());
    }

    /// A dry run classifies everything but writes no archive.
    #[test]
    fn test_dry_run_writes_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        sample_project(&root);

        let out = dir.path().join("would-be.pack");
        let mut opts = CreateOptions::new(&root, &out, "0.13.3");
        opts.dry_run = true;

        let report = create(&opts).expect("dry run should succeed");

        assert!(report.dry_run);
        assert_eq!(report.compressed_bytes, 0);
        assert!(!out.exists(), "dry run must not write an archive");
        // The classification is still complete, which is the point of asking.
        assert!(report.manifest.stats.file_count > 0);
        assert!(
            report
                .manifest
                .skipped_secret
                .iter()
                .any(|s| s.path == ".env"),
            "a dry run still reports what would be left behind"
        );
    }

    /// A project-specific secret name declared in config is honored end to end.
    #[test]
    fn test_custom_secret_glob_reaches_the_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("keep-me.txt"), "content");
        touch(&root.join("my-app-keys.json"), "SECRET");
        touch(&root.join("prod.vault"), "SECRET");

        let out = dir.path().join("proj.pack");
        let mut opts = CreateOptions::new(&root, &out, "0.13.3");
        opts.rules = crate::rules::PackRules::new(&crate::rules::RuleOverrides {
            secret_globs: vec!["my-app-keys.json".to_string(), "*.vault".to_string()],
            ..Default::default()
        })
        .expect("rules compile");

        let report = create(&opts).expect("create");

        let skipped: Vec<&str> = report
            .manifest
            .skipped_secret
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert!(skipped.contains(&"my-app-keys.json"));
        assert!(skipped.contains(&"prod.vault"));

        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == "keep-me.txt"));
        assert!(!payload.iter().any(|p| p == "my-app-keys.json"));
        assert!(!payload.iter().any(|p| p == "prod.vault"));
    }

    /// `keep` overrides a built-in exclusion end to end.
    #[test]
    fn test_keep_carries_a_builtin_secret() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join(".npmrc"), "registry=...");

        let out = dir.path().join("proj.pack");
        let mut opts = CreateOptions::new(&root, &out, "0.13.3");
        opts.rules = crate::rules::PackRules::new(&crate::rules::RuleOverrides {
            keep: vec![".npmrc".to_string()],
            ..Default::default()
        })
        .expect("rules compile");

        let report = create(&opts).expect("create");
        assert!(
            report.manifest.skipped_secret.is_empty(),
            "keep must remove it from the skip list"
        );
        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == ".npmrc"));
    }

    /// An extra cache directory declared in config is pruned and recorded.
    #[test]
    fn test_custom_cache_dir_is_pruned() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("src/main.rs"), "fn main() {}");
        touch(&root.join("dist/bundle.js"), "built");

        let out = dir.path().join("proj.pack");
        let mut opts = CreateOptions::new(&root, &out, "0.13.3");
        opts.rules = crate::rules::PackRules::new(&crate::rules::RuleOverrides {
            cache_dirs: vec!["dist".to_string()],
            ..Default::default()
        })
        .expect("rules compile");

        let report = create(&opts).expect("create");
        assert!(
            report
                .manifest
                .skipped_cache
                .iter()
                .any(|c| c.path == "dist"),
            "custom cache must be recorded"
        );
        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(!payload.iter().any(|p| p.starts_with("dist")));
        assert!(payload.iter().any(|p| p == "src/main.rs"));
    }

    /// Without that config, `dist/` is packed — it is source in many projects.
    #[test]
    fn test_dist_is_packed_by_default() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("dist/hand-written.js"), "source");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == "dist/hand-written.js"));
    }

    /// A project with one file `create` cannot read, so the run fails after
    /// the archive has been started. Returns `None` when the process can read
    /// the file anyway (running as root), where the failure cannot be staged.
    #[cfg(unix)]
    fn project_that_fails_midway(root: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        touch(&root.join("a.txt"), "readable");
        let locked = root.join("b.txt");
        touch(&locked, "unreadable");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        if File::open(&locked).is_ok() {
            return None;
        }
        Some(locked)
    }

    /// Paths in `dir` other than `keep`, to catch a partial file left beside
    /// the output under another name.
    #[cfg(unix)]
    fn others_in(dir: &Path, keep: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").path())
            .filter(|p| p != keep)
            .collect()
    }

    /// A failed `create` leaves nothing at the output path — a partial archive
    /// there would read as a good one to anything that only checks the head.
    #[cfg(unix)]
    #[test]
    fn test_failed_create_leaves_no_partial_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        let Some(_locked) = project_that_fails_midway(&root) else {
            return;
        };
        let out_dir = dir.path().join("out");
        let out = out_dir.join("proj.pack");

        let result = create(&CreateOptions::new(&root, &out, "0.13.3"));

        assert!(result.is_err(), "an unreadable file must fail the run");
        assert!(!out.exists(), "nothing may appear at the output path");
        assert!(
            others_in(&out_dir, &out).is_empty(),
            "no partial file may be left beside it either"
        );
    }

    /// A failed `create` over an existing archive leaves that archive as it was.
    #[cfg(unix)]
    #[test]
    fn test_failed_create_keeps_the_previous_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        let Some(_locked) = project_that_fails_midway(&root) else {
            return;
        };
        let out = dir.path().join("proj.pack");
        fs::write(&out, b"previous archive").expect("write");

        let result = create(&CreateOptions::new(&root, &out, "0.13.3"));

        assert!(result.is_err());
        assert_eq!(
            fs::read(&out).expect("read"),
            b"previous archive",
            "the archive that was there must survive a failed run"
        );
        assert!(
            others_in(dir.path(), &out).iter().all(|p| p == &root),
            "no partial file may be left beside it"
        );
    }

    /// A successful `create` over an existing archive replaces it.
    #[test]
    fn test_create_replaces_an_existing_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        let out = dir.path().join("proj.pack");
        fs::write(&out, b"previous archive").expect("write");

        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        assert_eq!(
            inspect::inspect(&out).expect("inspect").project_name,
            "proj"
        );
    }

    /// The archive gets the mode a plain `File::create` would give it, not the
    /// owner-only mode of a temporary file.
    #[cfg(unix)]
    #[test]
    fn test_archive_mode_follows_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        let plain = dir.path().join("plain");
        File::create(&plain).expect("create");
        let out = dir.path().join("proj.pack");

        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let mode = |p: &Path| fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&out), mode(&plain));
    }

    fn read_all(reader: &mut impl Read) -> Vec<u8> {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).expect("read");
        out
    }

    /// A source shorter than the promised size is padded with zeroes, and the
    /// padding is counted.
    #[test]
    fn test_exact_reader_pads_a_short_source() {
        let mut reader = ExactReader::new(&b"abc"[..], 8);
        let out = read_all(&mut reader);

        assert_eq!(out, b"abc\0\0\0\0\0");
        assert_eq!(reader.padded_bytes(), 5);
        assert_eq!(reader.truncated_bytes(), 0);
        assert_eq!(reader.sha256_hex(), trailer::sha256_hex(&out));
    }

    /// A source longer than the promised size is cut at it, and the excess is
    /// flagged.
    #[test]
    fn test_exact_reader_cuts_a_long_source() {
        let mut reader = ExactReader::new(&b"abcdefgh"[..], 3);
        let out = read_all(&mut reader);

        assert_eq!(out, b"abc");
        assert_eq!(reader.padded_bytes(), 0);
        assert!(reader.truncated_bytes() >= 1);
        assert_eq!(reader.sha256_hex(), trailer::sha256_hex(b"abc"));
    }

    /// A source of exactly the promised size passes through untouched.
    #[test]
    fn test_exact_reader_passes_an_exact_source() {
        let mut reader = ExactReader::new(&b"abcd"[..], 4);
        let out = read_all(&mut reader);

        assert_eq!(out, b"abcd");
        assert_eq!(reader.padded_bytes(), 0);
        assert_eq!(reader.truncated_bytes(), 0);
        assert_eq!(reader.sha256_hex(), trailer::sha256_hex(b"abcd"));
    }

    /// An empty promise over a source that has grown yields nothing and flags it.
    #[test]
    fn test_exact_reader_zero_size_flags_growth() {
        let mut reader = ExactReader::new(&b"xyz"[..], 0);
        assert!(read_all(&mut reader).is_empty());
        assert!(reader.truncated_bytes() >= 1);
        assert_eq!(reader.sha256_hex(), trailer::sha256_hex(b""));
    }

    /// Reading in tiny pieces gives the same bytes and the same hash as one big
    /// read, so the buffer size the caller picks cannot change the digest.
    #[test]
    fn test_exact_reader_is_buffer_size_independent() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut reader = ExactReader::new(&data[..], 1200);
        let mut out = Vec::new();
        let mut one = [0u8; 7];
        loop {
            let n = reader.read(&mut one).expect("read");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&one[..n]);
        }

        assert_eq!(out.len(), 1200);
        assert_eq!(&out[..1000], &data[..]);
        assert!(out[1000..].iter().all(|b| *b == 0));
        assert_eq!(reader.padded_bytes(), 200);
        assert_eq!(reader.sha256_hex(), trailer::sha256_hex(&out));
    }

    /// The archive that `create` writes ends with the trailer, outside the
    /// payload, and the manifest announces it.
    #[test]
    fn test_create_writes_trailer_last() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("src/main.rs"), "fn main() {}");
        let out = dir.path().join("proj.pack");

        let report = create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");
        assert_eq!(report.manifest.digest, Some(DigestAlgorithm::Sha256));

        let file = File::open(&out).expect("open");
        let decoder = zstd::stream::Decoder::new(file).expect("decoder");
        let mut tar = tar::Archive::new(decoder);
        let names: Vec<String> = tar
            .entries()
            .expect("entries")
            .map(|e| {
                e.expect("entry")
                    .path()
                    .expect("path")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names.first().map(String::as_str), Some(MANIFEST_NAME));
        assert_eq!(names.last().map(String::as_str), Some(TRAILER_NAME));
        assert_eq!(
            names.iter().filter(|n| n.as_str() == TRAILER_NAME).count(),
            1
        );
    }

    /// Packing a path that is not a directory is an error.
    #[test]
    fn test_create_rejects_non_directory() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("f.txt");
        touch(&file, "x");
        let out = dir.path().join("o.pack");
        assert!(matches!(
            create(&CreateOptions::new(&file, &out, "0.13.3")),
            Err(PackError::NotADirectory(_))
        ));
    }
}

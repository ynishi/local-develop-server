//! Read a pack's manifest without unpacking it.
//!
//! `pack.toml` is written as the archive's first entry, so answering "what is
//! in this pack, and what did it leave behind?" costs one small read rather
//! than a full decompression.
//!
//! That economy is also the limit of what [`inspect`] knows: it reads the head
//! of the archive and nothing else, so it **does not establish integrity**. A
//! truncated or corrupted archive whose first entry survives inspects as fine.
//! To check an archive use [`crate::integrity::verify_archive`], which reads all
//! of it.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::attention::{self, Attention, Operation, Outcome};
use crate::create::PAYLOAD_PREFIX;
use crate::error::PackError;
use crate::manifest::{MANIFEST_NAME, Manifest, PACK_FORMAT_VERSION};
use crate::record::{PackRecord, TrailerState, read_trailer_state};
use crate::trailer::TRAILER_NAME;

/// How much manifest this build will read into memory.
///
/// The manifest is decompressed before it can be parsed, and an archive decides
/// both how much it declares and how much it actually carries. Compressible
/// filler expands enormously — a few megabytes of zeroes become gigabytes — so
/// reading "the whole first entry" hands the archive control of how much memory
/// the process allocates, and one small file can end it.
///
/// The manifest records what was left behind rather than every packed file:
/// skipped secrets and caches, symlinks, worktrees. Sixty-four mebibytes is far
/// past what a real project produces — a hundred thousand records is a few tens
/// of megabytes — and still a bound.
const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// Read the manifest from a pack.
///
/// This reads only the manifest — the archive's first entry — and says nothing
/// about whether the rest of the archive is intact; use
/// [`crate::integrity::verify_archive`] for that.
///
/// # Arguments
///
/// * `archive` — Path to a `.pack` file.
///
/// # Returns
///
/// The embedded [`Manifest`].
///
/// # Errors
///
/// - [`PackError::Io`] if the file cannot be read or is not a valid zstd/tar stream.
/// - [`PackError::MissingManifest`] if the archive contains no `pack.toml`.
/// - [`PackError::ManifestTooLarge`] if the manifest exceeds
///   [`MAX_MANIFEST_BYTES`] — the archive is read before it is trusted, so how
///   much of it reaches memory cannot be the archive's decision.
/// - [`PackError::ManifestParse`] if the manifest is malformed.
pub fn inspect(archive: &Path) -> Result<Manifest, PackError> {
    let file = File::open(archive)?;
    let decoder = zstd::stream::Decoder::new(file)?;
    let mut tar = tar::Archive::new(decoder);

    // Only the first entry is examined: the manifest is written first, so
    // anything else there means this is not one of our archives and scanning
    // the rest of the payload would tell us nothing.
    Ok(read_head(tar.entries()?.next())?.manifest)
}

/// The archive's first entry, read as the manifest.
pub(crate) struct Head {
    /// The parsed manifest.
    pub(crate) manifest: Manifest,
    /// The manifest text exactly as the archive carried it, which is what the
    /// trailer's `manifest_sha256` was computed over.
    pub(crate) text: String,
}

/// Read the manifest out of an archive's first tar entry.
///
/// `inspect` and the integrity check both start the same way — the manifest is
/// the first entry, bounded in size, and anything else there means this is not
/// one of our archives — so the rule lives here once. The caller passes
/// whatever its entry iterator produced first, so verification can carry on
/// down the same iterator afterwards.
///
/// # Errors
///
/// - [`PackError::Io`] if the first entry cannot be read.
/// - [`PackError::MissingManifest`] if there is no first entry or it is not
///   `pack.toml`.
/// - [`PackError::ManifestTooLarge`] / [`PackError::ManifestParse`] as for
///   [`inspect`].
pub(crate) fn read_head<R: Read>(
    first: Option<io::Result<tar::Entry<'_, R>>>,
) -> Result<Head, PackError> {
    if let Some(first) = first {
        let mut entry = first?;
        let path = entry.path()?.to_path_buf();
        if path.as_os_str() == MANIFEST_NAME {
            let mut text = String::new();
            // One byte past the limit, so an over-long manifest is detected by
            // having read it rather than by believing the declared size.
            let read = entry
                .by_ref()
                .take(MAX_MANIFEST_BYTES + 1)
                .read_to_string(&mut text)? as u64;
            if read > MAX_MANIFEST_BYTES {
                return Err(PackError::ManifestTooLarge {
                    limit: MAX_MANIFEST_BYTES,
                });
            }
            let manifest = Manifest::from_toml(&text)?;
            return Ok(Head { manifest, text });
        }
    }

    Err(PackError::MissingManifest)
}

/// Refuse a manifest written by a newer pack format than this build reads.
///
/// # Errors
///
/// [`PackError::UnsupportedFormat`] when `manifest.format_version` is newer
/// than [`PACK_FORMAT_VERSION`].
pub(crate) fn ensure_supported(manifest: &Manifest) -> Result<(), PackError> {
    if manifest.format_version > PACK_FORMAT_VERSION {
        return Err(PackError::UnsupportedFormat {
            found: manifest.format_version,
            supported: PACK_FORMAT_VERSION,
        });
    }
    Ok(())
}

/// Verify that a pack can be read by this build.
///
/// This checks the format version only. It does not check that the archive is
/// complete or uncorrupted — see [`crate::integrity::verify_archive`] for that.
///
/// # Errors
///
/// - [`PackError::UnsupportedFormat`] if the archive was written by a newer
///   pack format than this build understands.
/// - Any error from [`inspect`].
pub fn verify(archive: &Path) -> Result<Manifest, PackError> {
    let manifest = inspect(archive)?;
    ensure_supported(&manifest)?;
    Ok(manifest)
}

/// List every payload path in a pack, relative to the project root.
///
/// Unlike [`inspect`] this walks the whole archive, so it costs a full
/// decompression pass.
///
/// # Errors
///
/// - [`PackError::UnusableArchiveEntry`] if the archive carries an entry a
///   restore would refuse; listing a pack that cannot be restored would
///   describe an operation that is not going to happen.
/// - [`PackError::Io`] if the archive cannot be read.
pub fn list_payload_paths(archive: &Path) -> Result<Vec<String>, PackError> {
    Ok(scan_payload(archive)?.paths)
}

/// Read an archive once, to the end, and return what it says about itself.
///
/// [`inspect`] stops after the manifest, so it cannot know what the trailer
/// holds. This reads everything — the manifest, then the payload paths, then the
/// trailer — in one pass over the payload, which is what a caller needs to
/// decide whether the archive has anything to attend to, trailer included.
///
/// Like [`inspect`] this does not check integrity: an archive that reads through
/// is not thereby intact. Use [`crate::integrity::verify_archive`] for that.
///
/// # Returns
///
/// The [`PackRecord`] (its trailer [`TrailerState::Read`], or
/// [`TrailerState::Absent`] for an archive written before trailers) and every
/// payload path.
///
/// # Errors
///
/// As [`inspect`] and [`list_payload_paths`].
pub fn inspect_full(archive: &Path) -> Result<(PackRecord, Vec<String>), PackError> {
    // The head is one small read; the payload pass below is the full one.
    let head = inspect(archive)?;
    let payload = scan_payload(archive)?;
    Ok((
        PackRecord {
            head,
            trailer: payload.trailer,
        },
        payload.paths,
    ))
}

/// What [`inspect_report`] found.
#[derive(Debug, Clone)]
pub struct InspectReport {
    /// The archive as read: the head always, the trailer only if the whole
    /// archive was read.
    pub record: PackRecord,
    /// Every payload path. `Some` only when the whole archive was read.
    pub files: Option<Vec<String>>,
    /// What needs attention, as far as [`Self::record`] can tell.
    ///
    /// When the trailer was not read this holds the head's items only; whether
    /// that is the whole story is what [`PackRecord::trailer`] says: `NotRead`
    /// means the trailer's items are missing, the other states mean they are
    /// all here (an `Unreadable` trailer is itself an item).
    pub attention: Vec<Attention>,
}

impl InspectReport {
    /// How the inspection ended: [`Outcome::Attention`] when there is anything in
    /// [`Self::attention`], else [`Outcome::Success`].
    pub fn outcome(&self) -> Outcome {
        Outcome::from_attention(&self.attention)
    }
}

/// Inspect an archive, reading as much of it as the caller asks for.
///
/// One entry point for both depths, so a caller does not choose between
/// [`inspect`] and [`inspect_full`] and then rebuild the attention list itself.
///
/// # Arguments
///
/// * `archive` — Path to a `.pack` file.
/// * `read_whole` — Read the whole archive (a full decompression), which gives
///   the payload paths and the trailer's items. `false` reads the manifest only.
///
/// # Errors
///
/// As [`inspect`], and as [`list_payload_paths`] when `read_whole`.
pub fn inspect_report(archive: &Path, read_whole: bool) -> Result<InspectReport, PackError> {
    let (record, files) = if read_whole {
        let (record, files) = inspect_full(archive)?;
        (record, Some(files))
    } else {
        let record = PackRecord {
            head: inspect(archive)?,
            trailer: TrailerState::NotRead,
        };
        (record, None)
    };
    let attention = attention::of_record(&record, Operation::Inspect);
    Ok(InspectReport {
        record,
        files,
        attention,
    })
}

/// What one decompression pass over the payload found.
pub(crate) struct Payload {
    /// Every payload path, relative to the project root.
    pub(crate) paths: Vec<String>,
    /// Hard links the archive carries, as `(path, target)` pairs. Restore does
    /// not create these, so a prediction has to name them too.
    pub(crate) hard_links: Vec<(String, String)>,
    /// What the pass saw of the trailer: read, absent, or present and
    /// unreadable. Never `NotRead`: the pass reads to the end.
    pub(crate) trailer: TrailerState,
}

/// Walk the payload once, applying the same entry-type policy the restore uses.
///
/// The policy lives in [`crate::restore::entry_plan`] so that a prediction and
/// the restore it predicts cannot drift apart: an entry type the restore would
/// refuse fails here as well, and one it would decline to create is collected
/// rather than counted as a file that is going to appear.
///
/// # Errors
///
/// - [`PackError::UnusableArchiveEntry`] for an entry the restore would refuse.
/// - [`PackError::Io`] if the archive cannot be read.
pub(crate) fn scan_payload(archive: &Path) -> Result<Payload, PackError> {
    use crate::restore::EntryPlan;

    let file = File::open(archive)?;
    let decoder = zstd::stream::Decoder::new(file)?;
    let mut tar = tar::Archive::new(decoder);

    let prefix = format!("{PAYLOAD_PREFIX}/");
    let mut payload = Payload {
        paths: Vec::new(),
        hard_links: Vec::new(),
        trailer: TrailerState::Absent,
    };
    let mut trailer_seen = false;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let s = entry.path()?.to_string_lossy().into_owned();
        if s == TRAILER_NAME {
            // The first trailer is the one that counts; what follows it is not
            // covered by it, and judging that is verify's job.
            if !trailer_seen {
                trailer_seen = true;
                payload.trailer = read_trailer_state(&mut entry);
            }
            continue;
        }
        let Some(rest) = s.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let rel = rest.trim_end_matches('/').to_string();

        match crate::restore::entry_plan(entry.header().entry_type()) {
            EntryPlan::Extract => payload.paths.push(rel),
            EntryPlan::HardLink => {
                let target = entry
                    .link_name()?
                    .map(|t| t.display().to_string())
                    .unwrap_or_default();
                payload.hard_links.push((rel, target));
            }
            EntryPlan::Refuse(kind) => {
                return Err(PackError::UnusableArchiveEntry {
                    path: rel,
                    kind: kind.to_string(),
                });
            }
        }
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create::{CreateOptions, create};
    use std::fs;
    use tempfile::TempDir;

    /// Inspecting something that is not a pack fails cleanly rather than panicking.
    #[test]
    fn test_inspect_rejects_non_archive() {
        let dir = TempDir::new().expect("tempdir");
        let bogus = dir.path().join("not.pack");
        fs::write(&bogus, b"definitely not zstd").expect("write");
        assert!(inspect(&bogus).is_err());
    }

    /// A pack whose first entry is not the manifest is rejected.
    #[test]
    fn test_inspect_requires_manifest_first() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("hand.pack");

        let file = fs::File::create(&out).expect("create");
        let encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        let mut builder = tar::Builder::new(encoder);
        let body = b"x";
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "payload/a.txt", &body[..])
            .expect("append");
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");

        assert!(matches!(inspect(&out), Err(PackError::MissingManifest)));
    }

    /// An archive in the shape v0.24.1 wrote: a manifest and a payload, no
    /// digest and no trailer.
    fn old_archive(path: &Path) {
        archive_with_trailer(path, None);
    }

    /// The same, with a `pack.trailer.toml` entry holding `trailer` after the
    /// payload when one is given.
    fn archive_with_trailer(path: &Path, trailer: Option<&str>) {
        let manifest = "\
format_version = 2
created_at = \"2026-08-10T00:00:00Z\"
source_root = \"/tmp/proj\"
project_name = \"proj\"
lds_version = \"0.24.1\"

[stats]
file_count = 1
symlink_count = 0
total_bytes = 1

[[skipped_secret]]
path = \".env\"
reason = \"secret\"
";
        let file = fs::File::create(path).expect("create");
        let encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        let mut builder = tar::Builder::new(encoder);
        let entries = [("pack.toml", manifest), ("payload/a.txt", "a")]
            .into_iter()
            .chain(trailer.map(|t| ("pack.trailer.toml", t)));
        for (name, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body.as_bytes())
                .expect("append");
        }
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");
    }

    /// Reading a new archive to the end yields its trailer, with what the pack
    /// run recorded in it, and every payload path.
    #[test]
    fn test_inspect_full_reads_the_trailer_of_a_new_archive() {
        use crate::trailer::{DropCause, DroppedRecord};

        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path())
            .expect("canonicalize")
            .join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("a.txt"), "a").expect("write");
        fs::write(root.join("b.txt"), "b").expect("write");
        let out = dir.path().join("proj.pack");
        let opts = CreateOptions::new(&root, &out, "0.25.0");
        let scanned = crate::scan::scan_with(&root, &opts.rules).expect("scan");
        fs::remove_file(root.join("b.txt")).expect("remove");
        crate::create::create_from_scan(&opts, &root, &scanned).expect("create");

        let (record, paths) = inspect_full(&out).expect("inspect_full");
        assert_eq!(paths, vec!["a.txt".to_string()]);
        assert_eq!(record.head.project_name, "proj");
        let TrailerState::Read(trailer) = &record.trailer else {
            panic!("expected a trailer, got {:?}", record.trailer);
        };
        assert_eq!(
            trailer.dropped_during_pack,
            vec![DroppedRecord {
                path: "b.txt".to_string(),
                cause: DropCause::Vanished,
            }]
        );
        assert_eq!(trailer.written.file_count, 1);
    }

    /// An archive written before trailers reads through and says it has none —
    /// which is not the same as not having looked.
    #[test]
    fn test_inspect_full_marks_an_old_archive_absent() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("old.pack");
        old_archive(&out);

        let (record, paths) = inspect_full(&out).expect("inspect_full");
        assert_eq!(paths, vec!["a.txt".to_string()]);
        assert!(matches!(record.trailer, TrailerState::Absent));
        assert_eq!(list_payload_paths(&out).expect("list"), paths);
    }

    /// `inspect_report` at the two depths: the head alone says it did not read
    /// the trailer, and the whole archive says what the trailer holds.
    #[test]
    fn test_inspect_report_depths() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("a.txt"), "a").expect("write");
        fs::write(root.join(".env"), "S=1").expect("write");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");

        let head = inspect_report(&out, false).expect("head");
        assert!(matches!(head.record.trailer, TrailerState::NotRead));
        assert!(head.files.is_none());

        let whole = inspect_report(&out, true).expect("whole");
        assert!(matches!(whole.record.trailer, TrailerState::Read(_)));
        assert_eq!(whole.files, Some(vec!["a.txt".to_string()]));

        for report in [&head, &whole] {
            assert_eq!(
                report.attention,
                vec![Attention::SecretNotCarried {
                    path: ".env".to_string()
                }]
            );
            assert_eq!(report.outcome(), Outcome::Attention);
        }
    }

    /// A trailer that is there and cannot be understood is not a clean archive:
    /// inspected whole it is `Unreadable` and an attention item, and `inspect`
    /// of the head alone still does not look.
    #[test]
    fn test_garbage_trailer_is_unreadable_and_attention() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("broken.pack");
        archive_with_trailer(&out, Some("this is { not a trailer"));

        let (record, _) = inspect_full(&out).expect("inspect_full");
        assert!(
            matches!(record.trailer, TrailerState::Unreadable { .. }),
            "{:?}",
            record.trailer
        );

        let whole = inspect_report(&out, true).expect("whole");
        assert!(
            whole
                .attention
                .iter()
                .any(|a| matches!(a, Attention::TrailerUnreadable { .. })),
            "{:?}",
            whole.attention
        );
        assert_eq!(whole.outcome(), Outcome::Attention);

        let head = inspect_report(&out, false).expect("head");
        assert!(matches!(head.record.trailer, TrailerState::NotRead));
        assert!(
            !head
                .attention
                .iter()
                .any(|a| matches!(a, Attention::TrailerUnreadable { .. }))
        );
    }

    /// An old archive inspected whole has the head's items and no trailer's.
    #[test]
    fn test_inspect_report_of_an_old_archive_has_head_items_only() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("old.pack");
        old_archive(&out);

        let report = inspect_report(&out, true).expect("report");
        assert_eq!(
            report.attention,
            vec![Attention::SecretNotCarried {
                path: ".env".to_string()
            }]
        );
        assert!(
            !report
                .attention
                .iter()
                .any(|a| matches!(a, Attention::Unverifiable { .. }))
        );
    }

    /// `verify` accepts a pack this build wrote.
    #[test]
    fn test_verify_accepts_current_format() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/main.rs"), "fn main() {}").expect("write");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let manifest = verify(&out).expect("verify");
        assert_eq!(manifest.format_version, PACK_FORMAT_VERSION);
    }
}

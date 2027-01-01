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

use crate::attention::{self, Attention, Operation, Outcome};
use crate::error::PackError;
use crate::manifest::{
    DigestAlgorithm, MANIFEST_NAME, Manifest, PACK_FORMAT_VERSION, RuleSet, Stats,
};
use crate::record::{PackRecord, TrailerState, TrailerSummary};
use crate::rules::PackRules;
use crate::scan::{self, Entry, EntryClass, EntryKind, FileId, Scan};
use crate::trailer::{
    self, ChangeKind, ChangedRecord, DropCause, DroppedRecord, TRAILER_NAME, Trailer, TrailerEntry,
};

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
    /// Paths the scan listed for the payload that the write found changed into
    /// something it would not pack, or gone — each with what it found.
    ///
    /// The manifest cannot hold these: it is written first, from the scan, and
    /// this is only learned while the payload is being written. The archive's
    /// trailer carries the same list. Empty on a dry run, which reads nothing.
    pub dropped_during_pack: Vec<DroppedRecord>,
    /// Files that are in the payload but were found to have changed while they
    /// were being packed, each with every change found.
    ///
    /// The run was not stopped and the archive verifies; this says that what
    /// was read of these may not be a consistent view of the file. A file whose
    /// only change is [`ChangeKind::ReplacedSinceScan`] is listed here but is not
    /// in [`Self::attention`]. The archive's trailer carries the same list.
    /// Empty on a dry run, which reads nothing.
    pub changed_during_pack: Vec<ChangedRecord>,
    /// What actually went into the payload, as recorded in the trailer.
    ///
    /// The manifest's own `stats` are the scan's plan; they count every path in
    /// [`Self::dropped_during_pack`] too. On a dry run, which writes nothing,
    /// this is the plan.
    pub written: Stats,
    /// The archive as a reader of it would see it: [`Self::manifest`] as the head,
    /// and the trailer as it was written.
    ///
    /// On a dry run nothing was written, so the trailer is
    /// [`TrailerState::NotRead`] and [`Self::attention`] holds only what the
    /// manifest says.
    pub record: PackRecord,
    /// What needs attention after this run: secrets that were not carried,
    /// links that leave the project, worktrees packed separately, files that
    /// changed while they were read, and paths that changed before they could
    /// be read.
    ///
    /// Built by [`attention::of_record`] from [`Self::record`], so a run and a
    /// later `inspect` of its archive list the same items.
    pub attention: Vec<Attention>,
}

impl CreateReport {
    /// How the run ended: [`Outcome::Attention`] when there is anything in
    /// [`Self::attention`], else [`Outcome::Success`]. A run that failed returned
    /// an error and has no report.
    pub fn outcome(&self) -> Outcome {
        Outcome::from_attention(&self.attention)
    }

    /// Assemble the report, deriving the attention list from the record.
    fn new(
        manifest: Manifest,
        trailer: TrailerState,
        out_path: PathBuf,
        compressed_bytes: u64,
        dry_run: bool,
    ) -> Self {
        let (changed_during_pack, dropped_during_pack, written) = match &trailer {
            TrailerState::Read(summary) => (
                summary.changed_during_pack.clone(),
                summary.dropped_during_pack.clone(),
                summary.written.clone(),
            ),
            // A dry run reads nothing, so the plan is all there is. (`create`
            // never has an absent or broken trailer: it writes its own.)
            TrailerState::NotRead | TrailerState::Absent | TrailerState::Unreadable { .. } => {
                (Vec::new(), Vec::new(), manifest.stats.clone())
            }
        };
        let record = PackRecord {
            head: manifest.clone(),
            trailer,
        };
        let attention = attention::of_record(&record, Operation::Create);
        Self {
            manifest,
            out_path,
            compressed_bytes,
            dry_run,
            dropped_during_pack,
            changed_during_pack,
            written,
            record,
            attention,
        }
    }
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
    create_from_scan(opts, &root, &scanned)
}

/// Everything [`create`] does after the scan.
///
/// A separate function so that a test can change the tree between the scan and
/// the write — the window in which the write has to defend itself.
pub(crate) fn create_from_scan(
    opts: &CreateOptions,
    root: &Path,
    scanned: &Scan,
) -> Result<CreateReport, PackError> {
    let manifest = build_manifest(root, scanned, &opts.lds_version, &opts.rules);
    let manifest_toml = manifest.to_toml()?;

    if opts.dry_run {
        // Everything the caller needs to decide is in the manifest; stop
        // before the first byte is written.
        return Ok(CreateReport::new(
            manifest,
            TrailerState::NotRead,
            opts.out.clone(),
            0,
            true,
        ));
    }

    // One handle on the root for the whole run: every entry is opened relative
    // to it, so what is read can only be something under the root.
    let root_dir = RootDir::open(root)?;

    // Where the archive really goes: `out` itself, or what a symlink there
    // points at, so the link stays and its target is the file replaced.
    let target = resolve_output(&opts.out)?;
    let out_dir = match target.parent() {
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
    let staging = staging_file(&out_dir, &target)?;
    // Writing in place kept the mode of an archive that was already there;
    // the replacement keeps it too. Only "nothing there" means there is no mode
    // to keep; any other failure to look is an error, not a silent default.
    let existing = match std::fs::metadata(&target) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            discard(staging);
            return Err(e.into());
        }
    };
    if let Some(meta) = existing.filter(std::fs::Metadata::is_file)
        && let Err(e) = staging.as_file().set_permissions(meta.permissions())
    {
        discard(staging);
        return Err(e.into());
    }
    let summary = match write_archive(
        staging.as_file(),
        opts.compression_level,
        &manifest_toml,
        scanned,
        &root_dir,
    ) {
        Ok(result) => result,
        Err(e) => {
            discard(staging);
            return Err(e);
        }
    };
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
        .persist(&target)
        .map_err(|e| PackError::Io(e.error))?;

    Ok(CreateReport::new(
        manifest,
        TrailerState::Read(summary),
        opts.out.clone(),
        compressed_bytes,
        false,
    ))
}

/// The path the archive is finally written to.
///
/// `out` itself, unless it is a symlink: `File::create` used to write through
/// one, so the link is resolved and the file it names is replaced, the link
/// staying as it is. A symlink whose target does not exist is followed by hand,
/// as `File::create` did, so the target is created; the target's directory must
/// already exist, and more than 40 hops is an error, as the OS gives (`ELOOP`).
fn resolve_output(out: &Path) -> Result<PathBuf, PackError> {
    const MAX_HOPS: usize = 40;
    match std::fs::symlink_metadata(out) {
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::canonicalize(out) {
            Ok(resolved) => Ok(resolved),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut current = out.to_path_buf();
                for _ in 0..MAX_HOPS {
                    let t = std::fs::read_link(&current)?;
                    let next = if t.is_absolute() {
                        t
                    } else {
                        current.parent().unwrap_or(Path::new("")).join(t)
                    };
                    // Nothing at `next` is the end of the chain; any other
                    // failure to look is an error rather than "not a link".
                    let is_link = match std::fs::symlink_metadata(&next) {
                        Ok(m) => m.file_type().is_symlink(),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                        Err(e) => return Err(e.into()),
                    };
                    if is_link {
                        current = next;
                        continue;
                    }
                    let parent = next.parent().filter(|p| !p.as_os_str().is_empty());
                    if let Some(parent) = parent
                        && !parent.is_dir()
                    {
                        return Err(PackError::Io(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "output path {} is a symlink into {}, which does not exist",
                                out.display(),
                                parent.display()
                            ),
                        )));
                    }
                    return Ok(next);
                }
                Err(PackError::Io(io::Error::other(format!(
                    "too many levels of symbolic links following output path {}",
                    out.display()
                ))))
            }
            Err(e) => Err(e.into()),
        },
        // Not a symlink, or nothing there yet: the output path itself. Any
        // other failure to look at it is an error, not "not a link".
        Ok(_) => Ok(out.to_path_buf()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(out.to_path_buf()),
        Err(e) => Err(e.into()),
    }
}

/// Whether `name` has the shape of a file [`staging_file`] makes for an output
/// named `*.pack`: `.{out-name}.XXXXXX.partial` — hidden, the output name
/// ending in `.pack`, then exactly [`STAGING_RAND_LEN`] random alphanumerics.
///
/// The scan uses this to leave a staging file that a killed run left behind out
/// of the next pack. The random part is what keeps a user's own file with a
/// similar name (`.release.pack.notes.partial`) from being mistaken for one.
/// [`staging_file`] builds its names from the same parts, and a test keeps the
/// two agreeing.
pub(crate) fn is_staging_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix(STAGING_PREFIX_MARK)
        .and_then(|n| n.strip_suffix(STAGING_SUFFIX))
    else {
        return false;
    };
    let Some((out_name, random)) = stem.rsplit_once('.') else {
        return false;
    };
    out_name.ends_with(".pack")
        && random.len() == STAGING_RAND_LEN
        && random.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// What a staging file's name starts with.
const STAGING_PREFIX_MARK: &str = ".";
/// What a staging file's name ends with.
const STAGING_SUFFIX: &str = ".partial";
/// How many random characters a staging file's name carries.
const STAGING_RAND_LEN: usize = 6;

/// Open the file the archive is written to before it is renamed into place.
///
/// It sits in the destination's own directory, because only a rename within
/// one filesystem is atomic. The name is hidden and ends in `.partial`, so a
/// file left behind by a killed process is recognizable for what it is; for an
/// output named `*.pack` the name satisfies [`is_staging_name`].
fn staging_file(dir: &Path, out: &Path) -> Result<tempfile::NamedTempFile, PackError> {
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "pack".to_string());
    let prefix = format!("{STAGING_PREFIX_MARK}{name}.");
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(&prefix)
        .suffix(STAGING_SUFFIX)
        .rand_bytes(STAGING_RAND_LEN);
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
///
/// Returns what the trailer says about the run: what was written (see
/// [`CreateReport::written`]), the files that changed while they were read (see
/// [`CreateReport::changed_during_pack`]) and the paths that were in the scan but
/// not written (see [`CreateReport::dropped_during_pack`]).
fn write_archive(
    file: &File,
    compression_level: i32,
    manifest_toml: &str,
    scanned: &Scan,
    root: &RootDir,
) -> Result<TrailerSummary, PackError> {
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
        write_entry(&mut builder, root, entry, &mut written)?;
    }
    // Last, so its presence says the payload before it is all there. The
    // manifest's hash is taken from the very text that was written above.
    let trailer = Trailer {
        manifest_sha256: trailer::sha256_hex(manifest_toml.as_bytes()),
        entries: written.entries,
        written: written.stats.clone(),
        changed_during_pack: written.changed.clone(),
        dropped_during_pack: written.dropped.clone(),
    };
    write_trailer_entry(&mut builder, &trailer.to_toml()?)?;

    let encoder = builder.into_inner()?;
    let mut file = encoder.finish()?;
    file.flush()?;
    // The rename that follows makes the archive visible; the bytes have to be
    // on disk first, or a crash right after could expose an empty file.
    file.sync_all()?;
    Ok(TrailerSummary {
        changed_during_pack: written.changed,
        dropped_during_pack: written.dropped,
        written: written.stats,
    })
}

/// Assemble the manifest from a completed scan.
///
/// `command_line_rules` comes from the rules' invocation part and nothing
/// else, so the rules applied and the origin recorded cannot diverge.
fn build_manifest(root: &Path, scanned: &Scan, lds_version: &str, rules: &PackRules) -> Manifest {
    let inv = rules.invocation();
    let project_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());

    Manifest {
        format_version: PACK_FORMAT_VERSION,
        created_at: jiff::Timestamp::now().to_string(),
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
        skipped_special: scanned.skipped_special.clone(),
        skipped_cache: scanned.skipped_cache.clone(),
        skipped_secret: scanned.skipped_secret.clone(),
        symlinks: scanned.symlinks.clone(),
        worktrees: scanned.worktrees.clone(),
        worktree_of: scanned.worktree_of.clone(),
        command_line_rules: RuleSet {
            secret_globs: inv.secret_globs.clone(),
            cache_dirs: inv.cache_dirs.clone(),
            keep: inv.keep.clone(),
            no_link_report: inv.no_link_report.clone(),
        },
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
    /// Files that were written and found to have changed while being read.
    changed: Vec<ChangedRecord>,
    /// Entries the scan listed that were not written, with what was found.
    dropped: Vec<DroppedRecord>,
}

impl Written {
    /// Record what changed about a file that has just been written, if
    /// anything.
    ///
    /// The path *is* in the archive, so unlike [`Self::drop_entry`] this does
    /// not touch [`Self::entries`]; it only says that what was read may not be
    /// a consistent view of the file.
    fn change_entry(&mut self, entry: &Entry, changes: Vec<ChangeKind>) {
        if changes.is_empty() {
            return;
        }
        tracing::debug!(
            "changed while being packed, {}: {}",
            trailer::describe_changes(&changes),
            entry.rel
        );
        self.changed.push(ChangedRecord {
            path: entry.rel.clone(),
            changes,
        });
    }

    /// Record that `entry` is not going into the archive, and why.
    ///
    /// The path is absent from [`Self::entries`] on purpose — the trailer
    /// describes the archive, not the scan — so this list is where its absence
    /// is explained.
    fn drop_entry(&mut self, entry: &Entry, cause: DropCause) {
        tracing::debug!("not packed, {}: {}", cause.describe(), entry.rel);
        self.dropped.push(DroppedRecord {
            path: entry.rel.clone(),
            cause,
        });
    }
}

/// Write one scanned entry into the archive under the payload prefix, and
/// record it in `written`.
///
/// Only an entry that was really written is recorded in the trailer's entries.
/// One that is no longer what the scan saw — gone, or turned into a different
/// kind of thing, or behind a directory that was replaced — is skipped here and
/// recorded as dropped instead, so every path the scan listed is either in the
/// archive or explained.
///
/// Every entry is reached through [`RootDir`], never through `entry.abs` as a
/// path: a path is looked up afresh at each use, and by the time it is used a
/// component of it can have been swapped for a symlink to somewhere else.
fn write_entry<W: Write>(
    builder: &mut tar::Builder<W>,
    root: &RootDir,
    entry: &Entry,
    written: &mut Written,
) -> Result<(), PackError> {
    let archive_path = format!("{PAYLOAD_PREFIX}/{}", entry.rel);

    match entry.kind {
        EntryKind::Dir => {
            let meta = match open_dir(root, entry)? {
                Observed::Seen(meta) => meta,
                Observed::Dropped(cause) => {
                    written.drop_entry(entry, cause);
                    return Ok(());
                }
            };
            // What `append_dir` does, with the metadata taken from the
            // directory that was opened instead of from a path looked up again.
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&meta);
            header.set_entry_type(tar::EntryType::Directory);
            builder.append_data(&mut header, &archive_path, io::empty())?;
            written.entries.push(TrailerEntry::Dir {
                path: entry.rel.clone(),
            });
        }
        EntryKind::File => {
            // A file can vanish between the scan and the write (a build running
            // in parallel, an editor swapping a temp file), or be replaced by a
            // fifo or a link. Record it and go on rather than abandoning the
            // whole pack.
            let (file, meta) = match open_regular(root, entry)? {
                OpenOutcome::Opened(file, meta) => (file, meta),
                OpenOutcome::Dropped(cause) => {
                    written.drop_entry(entry, cause);
                    return Ok(());
                }
            };
            #[cfg(test)]
            hooks::after_open(entry);
            // `append_file` would take the size from here and then copy until
            // the file ended, so a file that shrank or grew in between made the
            // header and the body disagree and corrupted every entry after it.
            // The size is fixed once, from the open file, and the reader below
            // delivers exactly that many bytes whatever the file does next.
            let mut header = tar::Header::new_gnu();
            // `Complete` is the mode `append_file` uses.
            header.set_metadata(&meta);
            let before = Snapshot::of(&meta);
            let mut reader = ExactReader::new(&file, meta.len());
            builder.append_data(&mut header, &archive_path, &mut reader)?;

            // Look again, at the descriptor that was read and at the path. The
            // content is already in the archive and stays there whatever this
            // finds: the point is to say whether it can be trusted as one
            // moment of the file.
            // A second look that fails must not cost the pack: the content is
            // already written. It is not read as "nothing changed" either: the
            // failure is kept as a value and `change_between` turns it into a
            // `NotRechecked` change, so the record says the check was not made.
            let after_fd = match file.metadata() {
                Ok(meta) => Ok(Snapshot::of(&meta)),
                Err(e) => {
                    tracing::warn!("could not look at {} after reading it: {e}", entry.rel);
                    Err(e.to_string())
                }
            };
            let after_path = observe_path(root, entry);
            written.change_entry(
                entry,
                change_between(
                    entry.id,
                    &before,
                    &after_fd,
                    &after_path,
                    reader.padded_bytes(),
                    reader.truncated_bytes(),
                ),
            );
            written.stats.file_count += 1;
            written.stats.total_bytes += meta.len();
            written.entries.push(TrailerEntry::File {
                path: entry.rel.clone(),
                sha256: reader.sha256_hex(),
            });
        }
        EntryKind::Symlink => {
            let target = match read_link(root, entry)? {
                Observed::Seen(target) => target,
                Observed::Dropped(cause) => {
                    written.drop_entry(entry, cause);
                    return Ok(());
                }
            };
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

// ---------------------------------------------------------------------------
// Noticing that a file changed while it was read
//
// A file is read once, from one descriptor, over a span of time in which
// anything may write to it. The archive gets whatever the reads returned, so the
// question is not "is the content right" but "can it be taken as one moment of
// the file". The answer comes from looking at the file system twice — when the
// file was opened and when the last byte was taken — and comparing. Nothing here
// reads a clock: every value compared is one the file system reported.
// ---------------------------------------------------------------------------

/// A time as the file system reports it: whole seconds and nanoseconds since the
/// epoch.
type Stamp = (i64, i64);

/// What the file system said about a file at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    /// Size in bytes.
    size: u64,
    /// Modification time; `None` where the platform does not say.
    ///
    /// The status-change time is deliberately not kept: it also moves when a
    /// file is unlinked, renamed over, linked or chmod-ed while it is read,
    /// none of which touches what was read, and reporting those as changes
    /// would mark an intact file as needing attention.
    mtime: Option<Stamp>,
    /// Which file this is: device and inode. `None` where the platform has none.
    id: Option<FileId>,
}

impl Snapshot {
    /// From the metadata of an open descriptor.
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: meta.len(),
                mtime: Some((meta.mtime(), meta.mtime_nsec())),
                id: FileId::of(meta),
            }
        }
        #[cfg(not(unix))]
        {
            let mtime = meta.modified().ok().and_then(|t| {
                let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
                Some((
                    i64::try_from(d.as_secs()).ok()?,
                    i64::from(d.subsec_nanos()),
                ))
            });
            Self {
                size: meta.len(),
                mtime,
                id: FileId::of(meta),
            }
        }
    }

    /// From a `stat` result, which is what `fstatat` gives for a path and which
    /// `std` has no way to wrap in a `Metadata`.
    ///
    /// The fields are what `std`'s own `MetadataExt` reads out of the same
    /// structure, so a snapshot taken this way compares equal to one taken from
    /// the metadata of the same file.
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // the widths differ by platform
    fn of_stat(st: &libc::stat) -> Self {
        Self {
            size: u64::try_from(st.st_size).unwrap_or(0),
            mtime: Some((st.st_mtime as i64, st.st_mtime_nsec as i64)),
            id: Some(FileId {
                dev: st.st_dev as u64,
                ino: st.st_ino as u64,
            }),
        }
    }
}

/// What a second look at a path found.
///
/// Three outcomes, kept apart: a path that is gone is a fact the pack can state
/// (what was written is still the opened file, intact), while a look that could
/// not be made says nothing about the file — and must not be taken for the
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Look {
    /// The path names this.
    Seen(Snapshot),
    /// The path names nothing.
    Gone,
    /// The look could not be made; why, in words.
    Failed(String),
}

/// Everything that is known to have changed about a file that was read, in the
/// order [`ChangeKind`] declares the kinds. Empty means nothing did.
///
/// The one place this is decided. `scan_id` is the file the scan listed;
/// `before` is the file as it was when opened and `after_fd` the same open
/// descriptor once the read was done; `after_path` is what the path names by
/// then. `padded` and `truncated` are the bytes the reader had to add or leave
/// out to keep to `before`'s size.
///
/// - [`ChangeKind::ReplacedSinceScan`]: the file opened is not the file scanned.
/// - [`ChangeKind::Shrank`] and [`ChangeKind::Grew`]: the read itself came up
///   short or found more.
/// - [`ChangeKind::Modified`]: the descriptor's modification time (or size)
///   moved, and neither of the above already says so — a file written in place
///   so that the read stayed the right length. The status-change time is not
///   consulted (see [`Snapshot::mtime`]). A size that differs here, with nothing padded
///   and nothing left out, changed after the last byte was taken.
/// - [`ChangeKind::Replaced`]: the path names another file now. A path that
///   names nothing ([`Look::Gone`]) is not a change: what was written is still
///   the file that was opened, intact.
/// - [`ChangeKind::NotRechecked`], last: a second look failed, at the
///   descriptor or at the path, so the checks that depend on it were not made.
///   The record says so instead of claiming nothing changed.
fn change_between(
    scan_id: Option<FileId>,
    before: &Snapshot,
    after_fd: &Result<Snapshot, String>,
    after_path: &Look,
    padded: u64,
    truncated: u64,
) -> Vec<ChangeKind> {
    let different_file =
        |a: Option<FileId>, b: Option<FileId>| matches!((a, b), (Some(a), Some(b)) if a != b);

    let mut changes = Vec::new();
    if different_file(scan_id, before.id) {
        changes.push(ChangeKind::ReplacedSinceScan);
    }
    if padded > 0 {
        changes.push(ChangeKind::Shrank {
            padded_bytes: padded,
        });
    }
    if truncated > 0 {
        changes.push(ChangeKind::Grew {
            truncated_bytes: truncated,
        });
    }
    let read_was_exact = padded == 0 && truncated == 0;
    if let Ok(after_fd) = after_fd
        && read_was_exact
        && (before.size != after_fd.size || before.mtime != after_fd.mtime)
    {
        changes.push(ChangeKind::Modified);
    }
    if let Look::Seen(p) = after_path
        && different_file(before.id, p.id)
    {
        changes.push(ChangeKind::Replaced);
    }

    let mut not_rechecked = Vec::new();
    if let Err(detail) = after_fd {
        not_rechecked.push(format!("the open file: {detail}"));
    }
    if let Look::Failed(detail) = after_path {
        not_rechecked.push(format!("the path: {detail}"));
    }
    if !not_rechecked.is_empty() {
        changes.push(ChangeKind::NotRechecked {
            detail: not_rechecked.join("; "),
        });
    }
    changes
}

/// What `entry`'s path names now.
///
/// This is a second look at a file that has already been read and written, so a
/// failure to make it must not abort a pack that has done the work: it is
/// returned as [`Look::Failed`] (and logged as a warning), which
/// [`change_between`] records as a change that could not be checked. A path that
/// is simply gone — or behind a directory that is — is [`Look::Gone`]; an
/// ancestor that was swapped for something that is not a directory is a look
/// that could not be made.
#[cfg(unix)]
fn observe_path(root: &RootDir, entry: &Entry) -> Look {
    let failed = |detail: String| {
        tracing::warn!("could not look at {} after reading it: {detail}", entry.rel);
        Look::Failed(detail)
    };
    let at = match locate(root, entry) {
        Ok(Locate::Found(at)) => at,
        Ok(Locate::Dropped(DropCause::Vanished)) => return Look::Gone,
        Ok(Locate::Dropped(cause)) => return failed(cause.describe()),
        Err(e) => return failed(e.to_string()),
    };
    match sys::stat_at(at.dirfd(), &at.name) {
        Ok(snapshot) => Look::Seen(snapshot),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Look::Gone,
        Err(e) => failed(e.to_string()),
    }
}

/// What `entry`'s path names now, by path; see the unix version.
#[cfg(not(unix))]
fn observe_path(_root: &RootDir, entry: &Entry) -> Look {
    match std::fs::symlink_metadata(&entry.abs) {
        Ok(meta) => Look::Seen(Snapshot::of(&meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Look::Gone,
        Err(e) => {
            tracing::warn!("could not look at {} after reading it: {e}", entry.rel);
            Look::Failed(e.to_string())
        }
    }
}

/// A point in the write that only a test can reach.
///
/// A file that changes *while it is being read* changes after it was opened and
/// before the last byte is taken; a test cannot place a change there from the
/// outside, so the write calls this once per file, right after the open.
#[cfg(test)]
mod hooks {
    use std::cell::RefCell;

    use crate::scan::Entry;

    type Hook = Box<dyn Fn(&Entry)>;

    thread_local! {
        static AFTER_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `body` with `hook` called for each file just after it is opened.
    pub(super) fn with_after_open<T>(
        hook: impl Fn(&Entry) + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                AFTER_OPEN.with(|h| *h.borrow_mut() = None);
            }
        }
        AFTER_OPEN.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        let _clear = Clear;
        body()
    }

    pub(super) fn after_open(entry: &Entry) {
        AFTER_OPEN.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(entry);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Reading entries without being led astray
//
// The scan and the write look at a live file system at two different moments.
// Between them a regular file can become a fifo (opening it blocks until
// someone writes to it), a symlink (opening it reads whatever it points at,
// which may be outside the project), or a directory; and a directory on the way
// to it can be replaced by a symlink to somewhere else entirely. None of that
// is allowed to stall the run or to carry foreign content into the archive.
// ---------------------------------------------------------------------------

/// What opening a regular file for packing found.
enum OpenOutcome {
    /// A regular file, open for reading, with its `fstat` taken from the open
    /// descriptor — so the size and mode are those of what will be read.
    Opened(File, std::fs::Metadata),
    /// Not a file that can be packed any more; the cause is recorded.
    Dropped(DropCause),
}

/// What looking at a directory or a symlink found.
enum Observed<T> {
    /// The thing the scan listed, still there.
    Seen(T),
    /// Not that any more; the cause is recorded.
    Dropped(DropCause),
}

/// The cause to record for a path that is `class` where something else was
/// expected.
fn became(class: EntryClass) -> DropCause {
    match class {
        EntryClass::Regular => DropCause::BecameFile,
        EntryClass::Dir => DropCause::BecameDir,
        EntryClass::Symlink => DropCause::BecameSymlink,
        EntryClass::Special(kind) => DropCause::BecameSpecial { kind },
    }
}

/// The project root, held open for the whole run.
///
/// Entries are opened relative to this descriptor one path component at a
/// time, never by a path that the system would resolve in one go. That is what
/// makes it structurally impossible to open something outside the root: each
/// step refuses to follow a symlink, so a replaced directory is found out at the
/// step where it was replaced instead of being walked through.
#[cfg(unix)]
struct RootDir {
    dir: std::os::fd::OwnedFd,
    /// The path the descriptor was opened from; entries are named below it.
    path: PathBuf,
}

#[cfg(unix)]
impl RootDir {
    /// Open the root directory.
    fn open(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        // std opens with `O_CLOEXEC`, so the descriptor does not leak into
        // anything this process starts.
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)?;
        Ok(Self {
            dir: dir.into(),
            path: path.to_path_buf(),
        })
    }

    /// The components of `entry` below the root, as the file system has them.
    ///
    /// They come from the entry's absolute path rather than from its `rel`,
    /// which is lossy for names that are not valid UTF-8: such a file must be
    /// opened under its real name, not under the name a report prints.
    fn components<'e>(&self, entry: &'e Entry) -> io::Result<Vec<&'e std::ffi::OsStr>> {
        let below = entry.abs.strip_prefix(&self.path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not below the project root", entry.abs.display()),
            )
        })?;
        let parts: Vec<_> = below.components().map(|c| c.as_os_str()).collect();
        if parts.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an entry cannot be the project root itself",
            ));
        }
        Ok(parts)
    }
}

/// Thin, checked wrappers over the `*at` system calls.
///
/// Everything `unsafe` in this file is here, and each block says why it holds.
#[cfg(unix)]
mod sys {
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;

    use super::Snapshot;
    use crate::scan::EntryClass;

    /// A component name as a C string. A NUL inside a name cannot be passed to
    /// the kernel, and no real file has one.
    pub(super) fn cstring(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a file name contains a NUL byte",
            )
        })
    }

    /// `openat(2)`, retried when interrupted.
    pub(super) fn openat(dirfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        loop {
            // SAFETY: `name` is a NUL-terminated string that lives across the
            // call, `dirfd` is a descriptor the caller keeps open, and
            // `O_CREAT` is never passed, so the variadic mode argument that
            // `openat` would then read is not needed.
            let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
            if fd >= 0 {
                // SAFETY: `openat` just returned this descriptor and nothing
                // else owns it, so `OwnedFd` is its only owner.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// What `name` is inside `dirfd`, without following it if it is a link.
    pub(super) fn class_at(dirfd: RawFd, name: &CStr) -> io::Result<EntryClass> {
        loop {
            let mut st = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `name` is a NUL-terminated string that lives across the
            // call, `dirfd` is a descriptor the caller keeps open, and `st`
            // points to writable storage the size of a `stat`.
            let rc = unsafe {
                libc::fstatat(
                    dirfd,
                    name.as_ptr(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                // SAFETY: a zero return means the kernel filled in `st`.
                let st = unsafe { st.assume_init() };
                return Ok(EntryClass::of_mode(st.st_mode));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// What `name` is inside `dirfd` right now, without following it if it is a
    /// link.
    pub(super) fn stat_at(dirfd: RawFd, name: &CStr) -> io::Result<Snapshot> {
        loop {
            let mut st = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `name` is a NUL-terminated string that lives across the
            // call, `dirfd` is a descriptor the caller keeps open, and `st`
            // points to writable storage the size of a `stat`.
            let rc = unsafe {
                libc::fstatat(
                    dirfd,
                    name.as_ptr(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                // SAFETY: a zero return means the kernel filled in `st`.
                let st = unsafe { st.assume_init() };
                return Ok(Snapshot::of_stat(&st));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// `readlinkat(2)`, growing the buffer until the whole target fits.
    pub(super) fn readlinkat(dirfd: RawFd, name: &CStr) -> io::Result<PathBuf> {
        let mut buf = vec![0u8; 256];
        loop {
            // SAFETY: `name` is a NUL-terminated string that lives across the
            // call, `dirfd` is a descriptor the caller keeps open, and `buf`
            // is writable for `buf.len()` bytes, which is the length passed.
            let n = unsafe {
                libc::readlinkat(
                    dirfd,
                    name.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            let Ok(n) = usize::try_from(n) else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            };
            // A result that fills the buffer may have been cut off.
            if n < buf.len() {
                buf.truncate(n);
                return Ok(PathBuf::from(OsString::from_vec(buf)));
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    /// Clear `O_NONBLOCK` on an open descriptor.
    ///
    /// The flag is only there so that opening could not block; reading a
    /// regular file is not meant to run in non-blocking mode.
    pub(super) fn clear_nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        // SAFETY: `raw` is a descriptor `fd` keeps open for the whole call, and
        // `F_GETFL` takes no further argument.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above; `F_SETFL` takes the new flags as an `int`.
        let rc = unsafe { libc::fcntl(raw, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The directory that holds an entry, opened step by step from the root.
#[cfg(unix)]
struct Located<'r> {
    root: &'r RootDir,
    /// The entry's parent directory, or `None` when that is the root itself.
    parent: Option<std::os::fd::OwnedFd>,
    /// The entry's own name inside that directory.
    name: std::ffi::CString,
}

#[cfg(unix)]
impl Located<'_> {
    fn dirfd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.parent
            .as_ref()
            .map_or_else(|| self.root.dir.as_raw_fd(), AsRawFd::as_raw_fd)
    }
}

#[cfg(unix)]
enum Locate<'r> {
    Found(Located<'r>),
    Dropped(DropCause),
}

/// Walk from the root to the directory that holds `entry`.
///
/// One component at a time, each opened with `O_NOFOLLOW | O_DIRECTORY` against
/// the directory before it, and each intermediate descriptor closed as soon as
/// the next is open. Nothing is cached: a directory that was fine for the
/// previous entry may have been replaced since. The cost is a handful of
/// `openat` calls per entry, which is small beside compressing its content.
///
/// A component that is a symlink (or anything but a directory) ends the walk
/// with [`DropCause::AncestorNotADirectory`] naming it, and one that is gone
/// with [`DropCause::Vanished`]. Anything else — permissions, I/O — is an error
/// that stops the run, as reading a file that cannot be read always has.
#[cfg(unix)]
fn locate<'r>(root: &'r RootDir, entry: &Entry) -> io::Result<Locate<'r>> {
    use std::os::fd::AsRawFd;

    let parts = root.components(entry)?;
    let Some((leaf, ancestors)) = parts.split_last() else {
        unreachable!("`components` never returns an empty list");
    };

    let mut current: Option<std::os::fd::OwnedFd> = None;
    for (i, part) in ancestors.iter().enumerate() {
        let dirfd = current
            .as_ref()
            .map_or_else(|| root.dir.as_raw_fd(), AsRawFd::as_raw_fd);
        let name = sys::cstring(part)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
        match sys::openat(dirfd, &name, flags) {
            // The previous directory descriptor is closed by this assignment.
            Ok(next) => current = Some(next),
            Err(e) => {
                return match e.raw_os_error() {
                    Some(libc::ELOOP | libc::ENOTDIR) => {
                        let ancestor = ancestors[..=i]
                            .iter()
                            .map(|p| p.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/");
                        Ok(Locate::Dropped(DropCause::AncestorNotADirectory {
                            ancestor,
                        }))
                    }
                    Some(libc::ENOENT) => Ok(Locate::Dropped(DropCause::Vanished)),
                    _ => Err(e),
                };
            }
        }
    }

    Ok(Locate::Found(Located {
        root,
        parent: current,
        name: sys::cstring(leaf)?,
    }))
}

/// Whether `open` refused a file because of what the file is.
///
/// `ELOOP` is a symlink under `O_NOFOLLOW`; `ENXIO` is a socket, or a fifo
/// that has no reader; `ENODEV` and the two "not supported" codes are other
/// kinds of object. The last two are the same number on Linux and differ
/// elsewhere, so each is compared on its own rather than listed as a pattern
/// that would repeat a value.
#[cfg(unix)]
fn refused_by_type(code: i32) -> bool {
    code == libc::ELOOP
        || code == libc::ENXIO
        || code == libc::ENODEV
        || code == libc::EOPNOTSUPP
        || code == libc::ENOTSUP
}

/// Turn a failed open of an entry's own name into a cause, or keep it an error.
///
/// `ENOENT` is the path having gone. A refusal `refuses` recognizes as being
/// about the type is checked with `fstatat` — the kernel's code says only that
/// the type was wrong, not what the type is — and the answer becomes the cause.
/// Whatever is left (permissions, a disk error), and a refusal when the thing
/// is in fact the `expected` class, is the original error: nothing here has
/// been explained, so the run does not pretend it has.
#[cfg(unix)]
fn explain_failure(
    at: &Located<'_>,
    err: io::Error,
    refuses: fn(i32) -> bool,
    expected: EntryClass,
) -> io::Result<DropCause> {
    let Some(code) = err.raw_os_error() else {
        return Err(err);
    };
    if code == libc::ENOENT {
        return Ok(DropCause::Vanished);
    }
    if !refuses(code) {
        return Err(err);
    }
    match sys::class_at(at.dirfd(), &at.name) {
        Ok(class) if class == expected => Err(err),
        Ok(class) => Ok(became(class)),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(DropCause::Vanished),
        Err(_) => Err(err),
    }
}

/// Open a scanned regular file for reading, without following a link and
/// without blocking.
///
/// The leaf is opened `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY`: a symlink is
/// refused instead of followed, a fifo opens at once instead of waiting for a
/// writer, and a terminal does not become the process's controlling one. The
/// open file is then `fstat`ed, and only a regular file is kept — a device or
/// a directory that opened fine is still not something to read. `O_NONBLOCK` is
/// cleared before the file is handed back.
///
/// # Errors
///
/// Any failure other than the path having gone or changed type, such as
/// permission denied; those stop the run.
#[cfg(unix)]
fn open_regular(root: &RootDir, entry: &Entry) -> io::Result<OpenOutcome> {
    let at = match locate(root, entry)? {
        Locate::Found(at) => at,
        Locate::Dropped(cause) => return Ok(OpenOutcome::Dropped(cause)),
    };
    // Look before opening: opening a device can itself do something (rewind a
    // tape, raise a serial line), so a path that is already known not to be a
    // regular file is never opened. The `fstat` after the open still decides,
    // for a path that changes between this look and the open.
    match sys::class_at(at.dirfd(), &at.name) {
        Ok(EntryClass::Regular) => {}
        Ok(class) => return Ok(OpenOutcome::Dropped(became(class))),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            return Ok(OpenOutcome::Dropped(DropCause::Vanished));
        }
        Err(e) => return Err(e),
    }
    let flags =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    let fd = match sys::openat(at.dirfd(), &at.name, flags) {
        Ok(fd) => fd,
        Err(e) => {
            return explain_failure(&at, e, refused_by_type, EntryClass::Regular)
                .map(OpenOutcome::Dropped);
        }
    };

    let file = File::from(fd);
    let meta = file.metadata()?;
    let class = EntryClass::of(meta.file_type());
    if class != EntryClass::Regular {
        return Ok(OpenOutcome::Dropped(became(class)));
    }
    sys::clear_nonblocking(&file)?;
    Ok(OpenOutcome::Opened(file, meta))
}

/// Open a scanned directory and take its metadata from the open descriptor.
///
/// Reached the same way as a file, so that the metadata is never that of a
/// directory outside the root.
#[cfg(unix)]
fn open_dir(root: &RootDir, entry: &Entry) -> io::Result<Observed<std::fs::Metadata>> {
    let at = match locate(root, entry)? {
        Locate::Found(at) => at,
        Locate::Dropped(cause) => return Ok(Observed::Dropped(cause)),
    };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = match sys::openat(at.dirfd(), &at.name, flags) {
        Ok(fd) => fd,
        Err(e) => {
            return explain_failure(
                &at,
                e,
                |code| code == libc::ELOOP || code == libc::ENOTDIR,
                EntryClass::Dir,
            )
            .map(Observed::Dropped);
        }
    };

    let meta = File::from(fd).metadata()?;
    let class = EntryClass::of(meta.file_type());
    if class != EntryClass::Dir {
        return Ok(Observed::Dropped(became(class)));
    }
    Ok(Observed::Seen(meta))
}

/// Read a scanned symlink's target, relative to the directory that holds it.
#[cfg(unix)]
fn read_link(root: &RootDir, entry: &Entry) -> io::Result<Observed<PathBuf>> {
    let at = match locate(root, entry)? {
        Locate::Found(at) => at,
        Locate::Dropped(cause) => return Ok(Observed::Dropped(cause)),
    };
    match sys::readlinkat(at.dirfd(), &at.name) {
        Ok(target) => Ok(Observed::Seen(target)),
        // `EINVAL` is "not a symlink".
        Err(e) => explain_failure(&at, e, |code| code == libc::EINVAL, EntryClass::Symlink)
            .map(Observed::Dropped),
    }
}

/// The project root on a platform without `openat`.
///
/// Entries here are opened by path, so the guarantees of the unix version do
/// not hold: a directory swapped for a symlink between the scan and the write is
/// followed, and a path that became a fifo is only caught after it has been
/// opened. What still holds is the part that needs no special calls — the
/// opened file is `fstat`ed and only a regular file is read, and a path that is
/// gone or changed type is recorded rather than aborting the run.
#[cfg(not(unix))]
struct RootDir;

#[cfg(not(unix))]
impl RootDir {
    fn open(_path: &Path) -> io::Result<Self> {
        Ok(Self)
    }
}

/// Open a scanned regular file by path; see [`RootDir`] for what that gives up.
#[cfg(not(unix))]
fn open_regular(_root: &RootDir, entry: &Entry) -> io::Result<OpenOutcome> {
    let file = match File::open(&entry.abs) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(OpenOutcome::Dropped(DropCause::Vanished));
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    let class = EntryClass::of(meta.file_type());
    if class != EntryClass::Regular {
        return Ok(OpenOutcome::Dropped(became(class)));
    }
    Ok(OpenOutcome::Opened(file, meta))
}

/// Take a scanned directory's metadata by path, without following a link.
#[cfg(not(unix))]
fn open_dir(_root: &RootDir, entry: &Entry) -> io::Result<Observed<std::fs::Metadata>> {
    let meta = match std::fs::symlink_metadata(&entry.abs) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Observed::Dropped(DropCause::Vanished));
        }
        Err(e) => return Err(e),
    };
    let class = EntryClass::of(meta.file_type());
    if class != EntryClass::Dir {
        return Ok(Observed::Dropped(became(class)));
    }
    Ok(Observed::Seen(meta))
}

/// Read a scanned symlink's target by path.
#[cfg(not(unix))]
fn read_link(_root: &RootDir, entry: &Entry) -> io::Result<Observed<PathBuf>> {
    match std::fs::read_link(&entry.abs) {
        Ok(target) => Ok(Observed::Seen(target)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Observed::Dropped(DropCause::Vanished)),
        Err(e) => Err(e),
    }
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
    #[cfg(unix)]
    use crate::manifest::{SpecialKind, SpecialRecord};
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

    /// `command_line_rules` records the invocation layer only; config rules
    /// apply but are not recorded, and a plain run writes no such key.
    #[test]
    fn test_create_records_only_invocation_rules() {
        use crate::rules::RuleOverrides;
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        sample_project(&root);
        touch(&root.join("keys.vault"), "v");
        touch(&root.join("a.cfg"), "c");

        let plain = create(&CreateOptions {
            dry_run: true,
            ..CreateOptions::new(&root, dir.path().join("p.pack"), "0.0.0")
        })
        .expect("plain");
        assert!(plain.manifest.command_line_rules.is_empty());
        assert!(
            !plain
                .manifest
                .to_toml()
                .expect("toml")
                .contains("command_line_rules")
        );

        let global = RuleOverrides {
            secret_globs: vec!["*.cfg".to_string()],
            ..Default::default()
        };
        let cli = RuleOverrides {
            secret_globs: vec!["*.vault".to_string()],
            ..Default::default()
        };
        let mut opts = CreateOptions::new(&root, dir.path().join("l.pack"), "0.0.0");
        opts.rules = PackRules::layered(&global, &cli).expect("rules");
        let report = create(&opts).expect("layered");
        let rec = &report.manifest.command_line_rules;
        assert_eq!(rec.secret_globs, ["*.vault"]);
        assert!(rec.cache_dirs.is_empty() && rec.keep.is_empty());
        let skipped: Vec<_> = report
            .manifest
            .skipped_secret
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert!(skipped.contains(&"keys.vault") && skipped.contains(&"a.cfg"));
        let back = inspect::inspect(&opts.out).expect("inspect");
        assert_eq!(back.command_line_rules.secret_globs, ["*.vault"]);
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
        let created_at = &report.manifest.created_at;
        assert!(created_at.ends_with('Z'), "not a UTC time: {created_at}");
        created_at
            .parse::<jiff::Timestamp>()
            .expect("created_at is an RFC 3339 time");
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

    /// The staging file's name is one the scan recognizes, and ordinary names
    /// are not.
    #[test]
    fn test_staging_file_name_is_a_staging_name() {
        let dir = TempDir::new().expect("tempdir");
        let staging = staging_file(dir.path(), Path::new("proj.pack")).expect("staging");
        let name = staging
            .path()
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        assert!(is_staging_name(&name), "{name}");
        assert!(!is_staging_name(".notes.partial"));
        assert!(!is_staging_name("x.pack.partial"));
        assert!(!is_staging_name(".proj.pack.ab12Cd"));
        assert!(is_staging_name(".proj.pack.ab12Cd.partial"));
        // A user's own file of a similar shape is not a staging file: the part
        // before `.partial` is not the random name tempfile makes.
        assert!(!is_staging_name(".release.pack.notes.partial"));
        assert!(!is_staging_name(".proj.pack.ab12C.partial"));
        assert!(!is_staging_name(".proj.pack.ab-2Cd.partial"));
        assert!(!is_staging_name(".proj.tar.ab12Cd.partial"));
    }

    /// An output that is a symlink is written through: the link stays and the
    /// file it names is the new archive.
    #[cfg(unix)]
    #[test]
    fn test_create_writes_through_a_symlinked_output() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        fs::create_dir_all(dir.path().join("elsewhere")).expect("mkdir");
        let real = dir.path().join("elsewhere/real.pack");
        fs::write(&real, b"old").expect("write");
        let out = dir.path().join("proj.pack");
        std::os::unix::fs::symlink(&real, &out).expect("symlink");

        let report = create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        assert_eq!(report.out_path, out);
        assert!(
            fs::symlink_metadata(&out)
                .expect("stat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            inspect::inspect(&real).expect("inspect real").project_name,
            "proj"
        );
        assert_eq!(
            inspect::inspect(&out).expect("inspect link").project_name,
            "proj"
        );
    }

    /// A symlink to nothing is followed, as `File::create` did: the target is
    /// created and the link stays.
    #[cfg(unix)]
    #[test]
    fn test_create_follows_a_dangling_symlinked_output() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        fs::create_dir_all(dir.path().join("elsewhere")).expect("mkdir");
        let out = dir.path().join("proj.pack");
        // Relative, so it is resolved against the link's own directory.
        std::os::unix::fs::symlink("elsewhere/new.pack", &out).expect("symlink");

        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        assert!(
            fs::symlink_metadata(&out)
                .expect("stat")
                .file_type()
                .is_symlink()
        );
        let new = dir.path().join("elsewhere/new.pack");
        assert_eq!(
            inspect::inspect(&new).expect("inspect").project_name,
            "proj"
        );
    }

    /// An archive that is replaced keeps its permissions.
    #[cfg(unix)]
    #[test]
    fn test_create_keeps_the_mode_of_an_existing_archive() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        let out = dir.path().join("proj.pack");
        fs::write(&out, b"old").expect("write");
        fs::set_permissions(&out, fs::Permissions::from_mode(0o640)).expect("chmod");

        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let mode = fs::metadata(&out).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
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

    /// A socket in the root does not stop the run.
    ///
    /// This is the reproduction for the abort: a directory holding a running
    /// program's state often has one, and `create` used to open it as a file.
    #[cfg(unix)]
    #[test]
    fn test_create_succeeds_with_a_socket_in_the_root() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        // Kept alive: the socket file must exist while `create` runs.
        let _listener =
            std::os::unix::net::UnixListener::bind(root.join("s.sock")).expect("bind socket");
        let out = dir.path().join("proj.pack");

        let report = create(&CreateOptions::new(&root, &out, "0.25.0"))
            .expect("a socket must not abort the pack");

        assert!(out.is_file());
        assert_eq!(
            report.manifest.skipped_special,
            vec![SpecialRecord {
                path: "s.sock".to_string(),
                kind: SpecialKind::Socket,
            }]
        );
        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == "a.txt"));
        assert!(
            !payload.iter().any(|p| p == "s.sock"),
            "a socket is not payload: {payload:?}"
        );
        assert!(matches!(
            crate::integrity::verify_archive(&out)
                .expect("verify")
                .outcome,
            crate::integrity::VerifyOutcome::Verified { .. }
        ));
        // The record travels in the archive's own manifest.
        assert_eq!(
            inspect::inspect(&out).expect("inspect").skipped_special,
            report.manifest.skipped_special
        );
    }

    /// Run `f` on another thread and fail, instead of hanging, if it does not
    /// finish: the bug being guarded against is a `create` that blocks forever.
    #[cfg(unix)]
    fn finishes_within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the run did not finish: it is blocked on a fifo")
    }

    /// A fifo in the root neither blocks the run nor ends up in the payload.
    #[cfg(unix)]
    #[test]
    fn test_create_does_not_block_on_a_fifo() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("run/b.txt"), "b");
        scan::make_fifo(&root.join("run/events"));
        let out = dir.path().join("proj.pack");

        let report = finishes_within({
            let (root, out) = (root.clone(), out.clone());
            move || create(&CreateOptions::new(&root, &out, "0.25.0"))
        })
        .expect("a fifo must not abort the pack");

        assert_eq!(
            report.manifest.skipped_special,
            vec![SpecialRecord {
                path: "run/events".to_string(),
                kind: SpecialKind::Fifo,
            }]
        );
        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == "run/b.txt"));
        assert!(!payload.iter().any(|p| p == "run/events"), "{payload:?}");
        assert!(matches!(
            crate::integrity::verify_archive(&out)
                .expect("verify")
                .outcome,
            crate::integrity::VerifyOutcome::Verified { .. }
        ));
    }

    /// An `Entry` as the scan would have made it, for a path that is then
    /// changed on disk.
    #[cfg(unix)]
    fn entry_at(root: &Path, rel: &str, kind: EntryKind) -> Entry {
        Entry {
            rel: rel.to_string(),
            abs: root.join(rel),
            kind,
            size: 0,
            id: None,
        }
    }

    /// What `open_regular` does with `rel`, expecting it to return.
    #[cfg(unix)]
    fn opened(root: &Path, rel: &str) -> io::Result<OpenOutcome> {
        let root_dir = RootDir::open(root).expect("open root");
        open_regular(&root_dir, &entry_at(root, rel, EntryKind::File))
    }

    #[cfg(unix)]
    fn dropped_cause(outcome: io::Result<OpenOutcome>) -> DropCause {
        match outcome.expect("open_regular should not fail") {
            OpenOutcome::Dropped(cause) => cause,
            OpenOutcome::Opened(..) => panic!("expected the entry to be dropped"),
        }
    }

    /// A file replaced by a symlink is not followed, and is recorded as one.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_refuses_a_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        touch(&root.join("target.txt"), "t");
        std::os::unix::fs::symlink("target.txt", root.join("f")).expect("symlink");

        assert_eq!(dropped_cause(opened(root, "f")), DropCause::BecameSymlink);
    }

    /// A file replaced by a fifo is recognized without waiting for a writer.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_does_not_block_on_a_fifo() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_path_buf();
        scan::make_fifo(&root.join("f"));

        let outcome = finishes_within(move || opened(&root, "f"));

        assert_eq!(
            dropped_cause(outcome),
            DropCause::BecameSpecial {
                kind: SpecialKind::Fifo
            }
        );
    }

    /// A file replaced by a socket is recognized rather than failing the run.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_recognizes_a_socket() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let _listener =
            std::os::unix::net::UnixListener::bind(root.join("f")).expect("bind socket");

        assert_eq!(
            dropped_cause(opened(root, "f")),
            DropCause::BecameSpecial {
                kind: SpecialKind::Socket
            }
        );
    }

    /// A file replaced by a directory is recorded as one.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_recognizes_a_directory() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::create_dir(root.join("f")).expect("mkdir");

        assert_eq!(dropped_cause(opened(root, "f")), DropCause::BecameDir);
    }

    /// A file that is gone is recorded as vanished, not an error.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_reports_a_missing_file_as_vanished() {
        let dir = TempDir::new().expect("tempdir");

        assert_eq!(
            dropped_cause(opened(dir.path(), "gone.txt")),
            DropCause::Vanished
        );
        assert_eq!(
            dropped_cause(opened(dir.path(), "no/such/dir/gone.txt")),
            DropCause::Vanished,
            "a missing ancestor is the file being gone, too"
        );
    }

    /// A directory on the way replaced by a symlink to the outside is not
    /// walked through: nothing outside the root is opened.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_does_not_walk_through_a_replaced_ancestor() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        touch(&outside.join("x"), "OUTSIDE");
        touch(&outside.join("deep/y"), "OUTSIDE");
        fs::create_dir_all(root.join("m")).expect("mkdir");
        std::os::unix::fs::symlink(&outside, root.join("a")).expect("symlink");
        std::os::unix::fs::symlink(outside.join("deep"), root.join("m/n")).expect("symlink");
        // Unreadable, so that opening it would be an error rather than a drop
        // (as an ordinary user; root reads it regardless, and the assertions
        // below still hold because the walk stops at the link).
        fs::set_permissions(outside.join("x"), fs::Permissions::from_mode(0o000)).expect("chmod");

        assert_eq!(
            dropped_cause(opened(&root, "a/x")),
            DropCause::AncestorNotADirectory {
                ancestor: "a".to_string()
            }
        );
        assert_eq!(
            dropped_cause(opened(&root, "m/n/y")),
            DropCause::AncestorNotADirectory {
                ancestor: "m/n".to_string()
            },
            "the ancestor is named by its path from the root"
        );
    }

    /// An ancestor replaced by a regular file is not a directory either.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_reports_an_ancestor_that_became_a_file() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        touch(&root.join("d"), "now a file");

        assert_eq!(
            dropped_cause(opened(root, "d/x")),
            DropCause::AncestorNotADirectory {
                ancestor: "d".to_string()
            }
        );
    }

    /// A regular file opens, reads its content, and is not left non-blocking.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_opens_a_regular_file() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        touch(&root.join("sub/f.txt"), "content");

        let OpenOutcome::Opened(mut file, meta) = opened(root, "sub/f.txt").expect("open_regular")
        else {
            panic!("a regular file must open");
        };

        assert_eq!(meta.len(), 7);
        assert_eq!(read_all(&mut file), b"content");
        // SAFETY: the descriptor belongs to `file`, which is alive; `F_GETFL`
        // takes no further argument.
        let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&file), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::O_NONBLOCK, 0, "reads must be ordinary reads");
    }

    /// A name with a NUL cannot reach the kernel and is reported as bad input.
    #[cfg(unix)]
    #[test]
    fn test_open_regular_rejects_a_nul_in_a_name() {
        use std::os::unix::ffi::OsStrExt;
        let dir = TempDir::new().expect("tempdir");
        let root_dir = RootDir::open(dir.path()).expect("open root");
        let mut entry = entry_at(dir.path(), "x", EntryKind::File);
        entry.abs = dir.path().join(std::ffi::OsStr::from_bytes(b"a\0b"));

        let Err(err) = open_regular(&root_dir, &entry) else {
            panic!("a NUL in a name must be an error");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// A directory entry is read through the same walk.
    #[cfg(unix)]
    #[test]
    fn test_open_dir_recognizes_what_replaced_it() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::create_dir(root.join("real")).expect("mkdir");
        touch(&root.join("now_file"), "f");
        std::os::unix::fs::symlink("real", root.join("now_link")).expect("symlink");
        let root_dir = RootDir::open(root).expect("open root");
        let look = |rel: &str| open_dir(&root_dir, &entry_at(root, rel, EntryKind::Dir));

        assert!(matches!(
            look("real").expect("dir"),
            Observed::Seen(meta) if meta.is_dir()
        ));
        assert!(matches!(
            look("now_file").expect("file"),
            Observed::Dropped(DropCause::BecameFile)
        ));
        assert!(matches!(
            look("now_link").expect("link"),
            Observed::Dropped(DropCause::BecameSymlink)
        ));
        assert!(matches!(
            look("gone").expect("gone"),
            Observed::Dropped(DropCause::Vanished)
        ));
    }

    /// A symlink entry is read through the same walk, and a path that stopped
    /// being a link is explained.
    #[cfg(unix)]
    #[test]
    fn test_read_link_recognizes_what_replaced_it() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        std::os::unix::fs::symlink("somewhere/else", root.join("link")).expect("symlink");
        touch(&root.join("now_file"), "f");
        fs::create_dir(root.join("now_dir")).expect("mkdir");
        let root_dir = RootDir::open(root).expect("open root");
        let look = |rel: &str| read_link(&root_dir, &entry_at(root, rel, EntryKind::Symlink));

        assert!(matches!(
            look("link").expect("link"),
            Observed::Seen(target) if target == Path::new("somewhere/else")
        ));
        assert!(matches!(
            look("now_file").expect("file"),
            Observed::Dropped(DropCause::BecameFile)
        ));
        assert!(matches!(
            look("now_dir").expect("dir"),
            Observed::Dropped(DropCause::BecameDir)
        ));
        assert!(matches!(
            look("gone").expect("gone"),
            Observed::Dropped(DropCause::Vanished)
        ));
    }

    /// A link target longer than the first buffer is read whole.
    #[cfg(unix)]
    #[test]
    fn test_read_link_reads_a_long_target() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let target = "t/".repeat(700);
        std::os::unix::fs::symlink(&target, root.join("long")).expect("symlink");
        let root_dir = RootDir::open(root).expect("open root");

        let seen =
            read_link(&root_dir, &entry_at(root, "long", EntryKind::Symlink)).expect("read_link");
        assert!(matches!(seen, Observed::Seen(t) if t == Path::new(&target)));
    }

    /// The report carries the same record a later reader of the archive gets,
    /// and its attention list is what that reader would list.
    #[test]
    fn test_report_record_and_attention_match_the_archive() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join(".env"), "S=1");
        let out = dir.path().join("proj.pack");

        let report = create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");

        assert!(matches!(report.record.trailer, TrailerState::Read(_)));
        assert_eq!(
            report.record.head.project_name,
            report.manifest.project_name
        );
        assert_eq!(
            report.attention,
            vec![Attention::SecretNotCarried {
                path: ".env".to_string()
            }]
        );
        assert_eq!(report.outcome(), Outcome::Attention);
        assert_eq!(
            report.attention,
            crate::inspect::inspect_report(&out, true)
                .expect("inspect")
                .attention,
            "a run and a later inspect list the same items"
        );
    }

    /// A project with nothing to look at is a plain success.
    #[test]
    fn test_clean_project_is_success() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");

        let report = create(&CreateOptions::new(
            &root,
            dir.path().join("proj.pack"),
            "0.25.0",
        ))
        .expect("create");
        assert!(report.attention.is_empty());
        assert_eq!(report.outcome(), Outcome::Success);
    }

    /// A dry run reads no trailer, so it lists the manifest's items only, and
    /// says its trailer was not read.
    #[test]
    fn test_dry_run_record_has_no_trailer() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join(".env"), "S=1");
        let mut opts = CreateOptions::new(&root, dir.path().join("proj.pack"), "0.25.0");
        opts.dry_run = true;

        let report = create(&opts).expect("create");
        assert!(matches!(report.record.trailer, TrailerState::NotRead));
        assert_eq!(report.attention.len(), 1);
        assert!(!opts.out.exists());
    }

    /// A path that vanished while packing is on the attention list, so an
    /// unattended run sees it.
    #[test]
    fn test_dropped_path_is_attention() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize({
            fs::create_dir_all(dir.path().join("proj")).expect("mkdir");
            dir.path().join("proj")
        })
        .expect("canonicalize");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("b.txt"), "b");
        let opts = CreateOptions::new(&root, dir.path().join("proj.pack"), "0.25.0");
        let scanned = scan::scan_with(&root, &opts.rules).expect("scan");
        fs::remove_file(root.join("b.txt")).expect("remove");

        let report = create_from_scan(&opts, &root, &scanned).expect("create");
        assert_eq!(
            report.attention,
            vec![Attention::DroppedDuringPack {
                path: "b.txt".to_string(),
                cause: DropCause::Vanished,
            }]
        );
        assert_eq!(report.outcome(), Outcome::Attention);
    }

    /// True if any entry body in the archive contains `needle`.
    #[cfg(unix)]
    fn archive_contains(archive: &Path, needle: &[u8]) -> bool {
        let decoder = zstd::stream::Decoder::new(File::open(archive).expect("open")).expect("zstd");
        let mut tar = tar::Archive::new(decoder);
        for entry in tar.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let mut body = Vec::new();
            entry.read_to_end(&mut body).expect("read");
            if body.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
        false
    }

    /// The end-to-end case for the escape: after the scan, a directory is
    /// replaced by a symlink to a directory outside the root. What is outside
    /// is not packed, and the paths are recorded instead.
    ///
    /// This runs the write step against a scan taken before the swap, through
    /// the same function `create` uses.
    #[cfg(unix)]
    #[test]
    fn test_directory_swapped_for_an_outside_link_after_the_scan_is_not_followed() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize({
            fs::create_dir_all(dir.path().join("proj")).expect("mkdir");
            dir.path().join("proj")
        })
        .expect("canonicalize");
        let outside = dir.path().join("outside");
        touch(&root.join("d/x"), "inside");
        touch(&root.join("keep.txt"), "kept");
        touch(&outside.join("x"), "SECRET-OUTSIDE");
        let opts = CreateOptions::new(&root, dir.path().join("proj.pack"), "0.25.0");
        let scanned = scan::scan_with(&root, &opts.rules).expect("scan");
        assert!(scanned.entries.iter().any(|e| e.rel == "d/x"));

        fs::remove_dir_all(root.join("d")).expect("remove d");
        std::os::unix::fs::symlink(&outside, root.join("d")).expect("symlink");

        let report = create_from_scan(&opts, &root, &scanned).expect("create");

        let payload = crate::inspect::list_payload_paths(&opts.out).expect("list");
        assert!(payload.iter().any(|p| p == "keep.txt"));
        assert!(
            !payload.iter().any(|p| p == "d/x"),
            "nothing may be packed through the swapped directory: {payload:?}"
        );
        assert!(
            !archive_contains(&opts.out, b"SECRET-OUTSIDE"),
            "content from outside the root must not be in the archive"
        );
        assert!(report.dropped_during_pack.contains(&DroppedRecord {
            path: "d/x".to_string(),
            cause: DropCause::AncestorNotADirectory {
                ancestor: "d".to_string()
            },
        }));
        assert!(report.dropped_during_pack.contains(&DroppedRecord {
            path: "d".to_string(),
            cause: DropCause::BecameSymlink,
        }));
        assert!(matches!(
            crate::integrity::verify_archive(&opts.out)
                .expect("verify")
                .outcome,
            crate::integrity::VerifyOutcome::Verified { .. }
        ));
    }

    /// Files that vanish, turn into fifos, or are replaced by other kinds of
    /// entry after the scan are recorded and the run goes on.
    #[cfg(unix)]
    #[test]
    fn test_entries_changed_after_the_scan_are_recorded_not_fatal() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join("proj")).expect("mkdir");
        let root = fs::canonicalize(dir.path().join("proj")).expect("canonicalize");
        touch(&root.join("keep.txt"), "kept");
        touch(&root.join("gone.txt"), "g");
        touch(&root.join("pipe.txt"), "p");
        touch(&root.join("was_file.txt"), "f");
        fs::create_dir(root.join("was_dir")).expect("mkdir");
        std::os::unix::fs::symlink("keep.txt", root.join("was_link")).expect("symlink");
        let out = dir.path().join("proj.pack");
        let opts = CreateOptions::new(&root, &out, "0.25.0");
        let scanned = scan::scan_with(&root, &opts.rules).expect("scan");

        fs::remove_file(root.join("gone.txt")).expect("remove");
        fs::remove_file(root.join("pipe.txt")).expect("remove");
        scan::make_fifo(&root.join("pipe.txt"));
        fs::remove_file(root.join("was_file.txt")).expect("remove");
        fs::create_dir(root.join("was_file.txt")).expect("mkdir");
        fs::remove_dir(root.join("was_dir")).expect("remove");
        touch(&root.join("was_dir"), "now a file");
        fs::remove_file(root.join("was_link")).expect("remove");
        touch(&root.join("was_link"), "now a file");

        let report = finishes_within({
            let (opts, root) = (opts.clone(), root.clone());
            move || create_from_scan(&opts, &root, &scanned)
        })
        .expect("create");

        let mut dropped: Vec<(String, DropCause)> = report
            .dropped_during_pack
            .iter()
            .map(|r| (r.path.clone(), r.cause.clone()))
            .collect();
        dropped.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            dropped,
            vec![
                ("gone.txt".to_string(), DropCause::Vanished),
                (
                    "pipe.txt".to_string(),
                    DropCause::BecameSpecial {
                        kind: SpecialKind::Fifo
                    }
                ),
                ("was_dir".to_string(), DropCause::BecameFile),
                ("was_file.txt".to_string(), DropCause::BecameDir),
                ("was_link".to_string(), DropCause::BecameFile),
            ]
        );
        let payload = crate::inspect::list_payload_paths(&out).expect("list");
        assert_eq!(payload, vec!["keep.txt".to_string()]);
        assert!(matches!(
            crate::integrity::verify_archive(&out)
                .expect("verify")
                .outcome,
            crate::integrity::VerifyOutcome::Verified { entries: 1 }
        ));
    }

    /// A canonical project root in a fresh temp dir, and the dir itself.
    fn project() -> (TempDir, PathBuf) {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join("proj")).expect("mkdir");
        let root = fs::canonicalize(dir.path().join("proj")).expect("canonicalize");
        (dir, root)
    }

    /// Scan `root`, run `change` once `rel` has been opened for reading, then
    /// write — the file changes while it is being packed.
    fn create_changing_while_open(
        dir: &TempDir,
        root: &Path,
        rel: &'static str,
        change: impl Fn(&Path) + 'static,
    ) -> (CreateOptions, CreateReport) {
        let opts = CreateOptions::new(root, dir.path().join("proj.pack"), "0.25.0");
        let scanned = scan::scan_with(root, &opts.rules).expect("scan");
        let path = root.join(rel);
        let report = hooks::with_after_open(
            move |entry| {
                if entry.rel == rel {
                    change(&path);
                }
            },
            || create_from_scan(&opts, root, &scanned),
        )
        .expect("create");
        (opts, report)
    }

    fn append(path: &Path, more: &str) {
        use std::io::Write as _;
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open")
            .write_all(more.as_bytes())
            .expect("append");
    }

    fn changed_of(report: &CreateReport, path: &str) -> Option<Vec<ChangeKind>> {
        report
            .changed_during_pack
            .iter()
            .find(|c| c.path == path)
            .map(|c| c.changes.clone())
    }

    /// The archive at `out` verifies, with `entries` entries.
    fn assert_verifies(out: &Path, entries: u64) {
        assert!(
            matches!(
                crate::integrity::verify_archive(out).expect("verify").outcome,
                crate::integrity::VerifyOutcome::Verified { entries: n } if n == entries
            ),
            "the archive must verify"
        );
    }

    /// The body of the payload file `rel` as the archive holds it.
    fn archived_body(archive: &Path, rel: &str) -> Vec<u8> {
        let decoder = zstd::stream::Decoder::new(File::open(archive).expect("open")).expect("zstd");
        let want = format!("{PAYLOAD_PREFIX}/{rel}");
        for entry in tar::Archive::new(decoder).entries().expect("entries") {
            let mut entry = entry.expect("entry");
            if entry.path().expect("path").to_string_lossy() == want {
                let mut body = Vec::new();
                entry.read_to_end(&mut body).expect("read");
                return body;
            }
        }
        panic!("{rel} is not in the archive");
    }

    /// Reproduction for #4 P4, and the end-to-end case for growth: a file that
    /// grows while it is being packed used to leave no trace beyond a log line —
    /// the run read as a plain success. Now it is a record with `Grew`, the run
    /// needs attention, the archive still verifies, and what is in it is the
    /// file as it was when it was opened.
    #[cfg(unix)]
    #[test]
    fn test_file_that_grows_while_being_packed_is_reported() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "0123456789");
        touch(&root.join("b.txt"), "other");

        let (opts, report) =
            create_changing_while_open(&dir, &root, "a.txt", |p| append(p, "-and-more"));

        assert_eq!(
            changed_of(&report, "a.txt"),
            Some(vec![ChangeKind::Grew { truncated_bytes: 1 }]),
            "{:?}",
            report.changed_during_pack
        );
        assert_eq!(report.changed_during_pack.len(), 1, "b.txt did not change");
        assert_eq!(
            report.attention,
            vec![Attention::ChangedDuringPack {
                path: "a.txt".to_string(),
                changes: vec![ChangeKind::Grew { truncated_bytes: 1 }],
            }]
        );
        assert_eq!(report.outcome(), Outcome::Attention);
        assert_eq!(archived_body(&opts.out, "a.txt"), b"0123456789");
        assert_verifies(&opts.out, 2);

        // A later reader of the archive sees the same record and the same item.
        let inspected = crate::inspect::inspect_report(&opts.out, true).expect("inspect");
        assert_eq!(inspected.attention, report.attention);
        assert_eq!(
            crate::integrity::verify_archive(&opts.out)
                .expect("verify")
                .attention,
            report.attention
        );
        let restored = crate::restore::restore(&crate::restore::RestoreOptions::new(
            &opts.out,
            dir.path().join("restored"),
        ))
        .expect("restore");
        assert_eq!(restored.attention, report.attention);
        assert!(restored.needs_attention());
    }

    /// A file that shrinks while it is being packed is zero-filled to the size
    /// it had when it was opened, and the record says by how much.
    #[cfg(unix)]
    #[test]
    fn test_file_that_shrinks_while_being_packed_is_reported() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "0123456789");

        let (opts, report) = create_changing_while_open(&dir, &root, "a.txt", |p| {
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .expect("open")
                .set_len(4)
                .expect("truncate");
        });

        assert_eq!(
            changed_of(&report, "a.txt"),
            Some(vec![ChangeKind::Shrank { padded_bytes: 6 }])
        );
        assert_eq!(report.outcome(), Outcome::Attention);
        assert_eq!(archived_body(&opts.out, "a.txt"), b"0123\0\0\0\0\0\0");
        assert_verifies(&opts.out, 1);
    }

    /// A file written in place while it is read, to the same length, is
    /// `Modified`: the times moved and nothing else says so. The times are set
    /// with `set_modified` rather than by waiting for the clock to tick, so the
    /// test cannot depend on how coarse the file system's timestamps are.
    #[cfg(unix)]
    #[test]
    fn test_file_modified_in_place_while_being_packed_is_reported() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "0123456789");

        let (opts, report) = create_changing_while_open(&dir, &root, "a.txt", |p| {
            let file = fs::OpenOptions::new().write(true).open(p).expect("open");
            let was = file
                .metadata()
                .expect("metadata")
                .modified()
                .expect("mtime");
            file.set_modified(was - std::time::Duration::from_secs(3600))
                .expect("set_modified");
        });

        assert_eq!(
            changed_of(&report, "a.txt"),
            Some(vec![ChangeKind::Modified])
        );
        assert_eq!(report.outcome(), Outcome::Attention);
        assert_verifies(&opts.out, 1);
    }

    /// A file renamed over after the scan — an editor's save — is packed as it
    /// is now, recorded as `ReplacedSinceScan`, and is not something to look
    /// at: the run is a plain success.
    #[cfg(unix)]
    #[test]
    fn test_file_replaced_by_rename_after_the_scan_is_recorded_not_attention() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "old content");
        touch(&root.join("b.txt"), "b");
        let opts = CreateOptions::new(&root, dir.path().join("proj.pack"), "0.25.0");
        let scanned = scan::scan_with(&root, &opts.rules).expect("scan");

        touch(&root.join(".a.txt.tmp"), "the saved content");
        fs::rename(root.join(".a.txt.tmp"), root.join("a.txt")).expect("rename");

        let report = create_from_scan(&opts, &root, &scanned).expect("create");

        assert_eq!(
            changed_of(&report, "a.txt"),
            Some(vec![ChangeKind::ReplacedSinceScan])
        );
        assert_eq!(report.changed_during_pack.len(), 1);
        assert!(
            report.attention.is_empty(),
            "a rename-save is recorded, not attention: {:?}",
            report.attention
        );
        assert_eq!(report.outcome(), Outcome::Success);
        assert_eq!(archived_body(&opts.out, "a.txt"), b"the saved content");
        assert_verifies(&opts.out, 2);

        // The trailer has it, and a later reader that lists attention does not.
        let TrailerState::Read(summary) = &report.record.trailer else {
            panic!("the run wrote a trailer");
        };
        assert_eq!(summary.changed_during_pack, report.changed_during_pack);
        assert!(
            crate::inspect::inspect_report(&opts.out, true)
                .expect("inspect")
                .attention
                .is_empty()
        );
    }

    /// A path that names another file once the read is done is `Replaced`, and
    /// what is in the archive is the file that was opened.
    #[cfg(unix)]
    #[test]
    fn test_path_replaced_while_being_packed_is_reported() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "opened");

        let (opts, report) = create_changing_while_open(&dir, &root, "a.txt", |p| {
            let tmp = p.with_file_name(".a.txt.tmp");
            fs::write(&tmp, "other file").expect("write");
            fs::rename(&tmp, p).expect("rename");
        });

        // Taking the path away from the opened file also moves that file's
        // status-change time (its link count dropped), so `Modified` may come
        // with it on a file system that reports that; `Replaced` is always
        // there, and last.
        let changes = changed_of(&report, "a.txt").expect("a record for a.txt");
        assert_eq!(changes.last(), Some(&ChangeKind::Replaced), "{changes:?}");
        assert!(
            changes
                .iter()
                .all(|c| matches!(c, ChangeKind::Modified | ChangeKind::Replaced)),
            "{changes:?}"
        );
        assert_eq!(report.outcome(), Outcome::Attention);
        assert_eq!(archived_body(&opts.out, "a.txt"), b"opened");
        assert_verifies(&opts.out, 1);
    }

    /// A path that is gone once the read is done is not a change: the bytes
    /// written are the opened file's, intact.
    #[cfg(unix)]
    #[test]
    fn test_path_removed_while_being_packed_is_not_a_change() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "opened");

        let (opts, report) = create_changing_while_open(&dir, &root, "a.txt", |p| {
            fs::remove_file(p).expect("remove");
        });

        // Unlinking changes the file's status-change time, which the descriptor
        // sees; the point is that the missing *path* is not itself reported.
        let changes = changed_of(&report, "a.txt").unwrap_or_default();
        assert!(!changes.contains(&ChangeKind::Replaced), "{changes:?}");
        assert!(report.dropped_during_pack.is_empty());
        assert_eq!(archived_body(&opts.out, "a.txt"), b"opened");
        assert_verifies(&opts.out, 1);
    }

    /// A project nothing touches records no change at all.
    #[test]
    fn test_untouched_files_record_no_change() {
        let (dir, root) = project();
        touch(&root.join("a.txt"), "a");
        touch(&root.join("sub/b.txt"), "b");
        touch(&root.join("empty.txt"), "");

        let report = create(&CreateOptions::new(
            &root,
            dir.path().join("proj.pack"),
            "0.25.0",
        ))
        .expect("create");

        assert!(report.changed_during_pack.is_empty());
        assert_eq!(report.outcome(), Outcome::Success);
    }

    // ---- change_between ----------------------------------------------------

    fn id(ino: u64) -> Option<FileId> {
        Some(FileId { dev: 1, ino })
    }

    /// A snapshot of file `ino`, `size` bytes, modified at `mtime`. The last
    /// argument is a status-change time the snapshot does not keep, so the
    /// cases below can show it is ignored.
    fn snap(ino: u64, size: u64, mtime: i64, _ctime: i64) -> Snapshot {
        Snapshot {
            size,
            mtime: Some((mtime, 0)),
            id: id(ino),
        }
    }

    /// `change_between` with the second looks given as plain snapshots (the
    /// descriptor's, and the path's when `path` is `Some`; `None` is a path that
    /// is gone), the way every case below but the failed looks has them.
    fn between(
        scan_id: Option<FileId>,
        before: &Snapshot,
        after_fd: &Snapshot,
        path: Option<&Snapshot>,
        padded: u64,
        truncated: u64,
    ) -> Vec<ChangeKind> {
        change_between(
            scan_id,
            before,
            &Ok(after_fd.clone()),
            &path.map_or(Look::Gone, |p| Look::Seen(p.clone())),
            padded,
            truncated,
        )
    }

    #[test]
    fn test_change_between_nothing_changed() {
        let s = snap(7, 10, 100, 100);
        assert_eq!(between(id(7), &s, &s.clone(), Some(&s), 0, 0), vec![]);
        // Nothing to compare to is nothing found: no identity on the scan, and
        // a path that is gone.
        assert_eq!(between(None, &s, &s.clone(), None, 0, 0), vec![]);
    }

    #[test]
    fn test_change_between_replaced_since_scan() {
        let s = snap(7, 10, 100, 100);
        assert_eq!(
            between(id(3), &s, &s.clone(), Some(&s), 0, 0),
            vec![ChangeKind::ReplacedSinceScan]
        );
        // A scan that had no identity cannot say the file was replaced.
        assert_eq!(between(None, &s, &s.clone(), Some(&s), 0, 0), vec![]);
    }

    #[test]
    fn test_change_between_shrank_and_grew() {
        let s = snap(7, 10, 100, 100);
        // The size moves with them, and mtime would too; neither adds `Modified`.
        let moved = snap(7, 4, 200, 200);
        assert_eq!(
            between(id(7), &s, &moved, Some(&moved), 6, 0),
            vec![ChangeKind::Shrank { padded_bytes: 6 }]
        );
        let moved = snap(7, 19, 200, 200);
        assert_eq!(
            between(id(7), &s, &moved, Some(&moved), 0, 1),
            vec![ChangeKind::Grew { truncated_bytes: 1 }]
        );
    }

    #[test]
    fn test_change_between_modified_by_time() {
        let s = snap(7, 10, 100, 100);
        assert_eq!(
            between(id(7), &s, &snap(7, 10, 101, 100), Some(&s), 0, 0),
            vec![ChangeKind::Modified],
            "mtime alone"
        );
        assert_eq!(
            between(id(7), &s, &snap(7, 10, 100, 101), Some(&s), 0, 0),
            Vec::<ChangeKind>::new(),
            "ctime alone moves on unlink, chmod or a new link; it is not a change to what was read"
        );
    }

    /// A size that moved after the last byte was taken, with nothing padded or
    /// left out, is still a change.
    #[test]
    fn test_change_between_size_differs_without_padding_or_truncation() {
        let s = snap(7, 10, 100, 100);
        assert_eq!(
            between(id(7), &s, &snap(7, 12, 100, 100), Some(&s), 0, 0),
            vec![ChangeKind::Modified]
        );
    }

    #[test]
    fn test_change_between_replaced() {
        let s = snap(7, 10, 100, 100);
        let other = snap(9, 10, 100, 100);
        assert_eq!(
            between(id(7), &s, &s.clone(), Some(&other), 0, 0),
            vec![ChangeKind::Replaced]
        );
        // The same inode on another device is another file.
        let mut elsewhere = s.clone();
        elsewhere.id = Some(FileId { dev: 2, ino: 7 });
        assert_eq!(
            between(id(7), &s, &s.clone(), Some(&elsewhere), 0, 0),
            vec![ChangeKind::Replaced]
        );
    }

    /// A path that is gone after the read says nothing, even though the file it
    /// named was open the whole time.
    #[test]
    fn test_change_between_a_gone_path_is_not_a_change() {
        let s = snap(7, 10, 100, 100);
        assert_eq!(
            change_between(id(7), &s, &Ok(s.clone()), &Look::Gone, 0, 0),
            vec![]
        );
    }

    /// A look that could not be made is not a look that found nothing: each
    /// failure becomes a `NotRechecked`, and the checks that needed the look are
    /// not made (a failed descriptor look cannot say `Modified`).
    #[test]
    fn test_change_between_a_failed_look_is_not_rechecked() {
        let s = snap(7, 10, 100, 100);

        assert_eq!(
            change_between(
                id(7),
                &s,
                &Err("EIO".to_string()),
                &Look::Seen(s.clone()),
                0,
                0
            ),
            vec![ChangeKind::NotRechecked {
                detail: "the open file: EIO".to_string()
            }],
            "the descriptor's look failed"
        );
        assert_eq!(
            change_between(
                id(7),
                &s,
                &Ok(s.clone()),
                &Look::Failed("EACCES".to_string()),
                0,
                0
            ),
            vec![ChangeKind::NotRechecked {
                detail: "the path: EACCES".to_string()
            }],
            "the path's look failed"
        );
        assert_eq!(
            change_between(
                id(7),
                &s,
                &Err("EIO".to_string()),
                &Look::Failed("EACCES".to_string()),
                0,
                0
            ),
            vec![ChangeKind::NotRechecked {
                detail: "the open file: EIO; the path: EACCES".to_string()
            }],
            "both failed: one record, both reasons"
        );
        // Last in the order, after what the looks that did work found.
        assert_eq!(
            change_between(
                id(3),
                &s,
                &Ok(s.clone()),
                &Look::Failed("EACCES".to_string()),
                0,
                1
            ),
            vec![
                ChangeKind::ReplacedSinceScan,
                ChangeKind::Grew { truncated_bytes: 1 },
                ChangeKind::NotRechecked {
                    detail: "the path: EACCES".to_string()
                },
            ]
        );
    }

    /// Everything at once comes out in the order `ChangeKind` declares, and
    /// `Modified` is left out because `Shrank` already says the file changed.
    #[test]
    fn test_change_between_several_at_once_in_declared_order() {
        let before = snap(7, 10, 100, 100);
        let after_fd = snap(7, 4, 200, 200);
        let other = snap(9, 4, 200, 200);
        assert_eq!(
            between(id(3), &before, &after_fd, Some(&other), 6, 0),
            vec![
                ChangeKind::ReplacedSinceScan,
                ChangeKind::Shrank { padded_bytes: 6 },
                ChangeKind::Replaced,
            ]
        );
        // Modified takes its place between Grew and Replaced when it applies.
        assert_eq!(
            between(id(3), &before, &snap(7, 10, 200, 100), Some(&other), 0, 0),
            vec![
                ChangeKind::ReplacedSinceScan,
                ChangeKind::Modified,
                ChangeKind::Replaced,
            ]
        );
        // Both a short and a long read can be seen in one pass of a file that
        // is rewritten; they come out as declared too.
        assert_eq!(
            between(id(7), &before, &after_fd, None, 2, 1),
            vec![
                ChangeKind::Shrank { padded_bytes: 2 },
                ChangeKind::Grew { truncated_bytes: 1 },
            ]
        );
    }

    /// A snapshot taken from a path with `fstatat` equals one taken from the
    /// open file's metadata, which is what makes the two comparable.
    #[cfg(unix)]
    #[test]
    fn test_snapshot_from_a_path_equals_one_from_the_open_file() {
        let (_dir, root) = project();
        touch(&root.join("a.txt"), "0123456789");
        let root_dir = RootDir::open(&root).expect("root");
        let entry = entry_at(&root, "a.txt", EntryKind::File);

        let OpenOutcome::Opened(file, meta) = open_regular(&root_dir, &entry).expect("open") else {
            panic!("expected the file to open");
        };
        let from_fd = Snapshot::of(&file.metadata().expect("fstat"));
        assert_eq!(from_fd, Snapshot::of(&meta));
        assert_eq!(observe_path(&root_dir, &entry), Look::Seen(from_fd));

        fs::remove_file(root.join("a.txt")).expect("remove");
        assert_eq!(observe_path(&root_dir, &entry), Look::Gone);
    }

    /// A path that cannot be reached because a directory on the way was
    /// replaced is a look that could not be made — not a path that is gone — and
    /// a directory that is itself gone is `Gone`.
    #[cfg(unix)]
    #[test]
    fn test_observe_path_tells_a_failed_look_from_a_gone_path() {
        let (dir, root) = project();
        touch(&root.join("d/x"), "x");
        touch(&root.join("e/y"), "y");
        let root_dir = RootDir::open(&root).expect("root");

        fs::remove_dir_all(root.join("d")).expect("remove d");
        std::os::unix::fs::symlink(dir.path(), root.join("d")).expect("symlink");
        let look = observe_path(&root_dir, &entry_at(&root, "d/x", EntryKind::File));
        assert!(
            matches!(&look, Look::Failed(detail) if detail.contains("`d`")),
            "{look:?}"
        );

        fs::remove_dir_all(root.join("e")).expect("remove e");
        assert_eq!(
            observe_path(&root_dir, &entry_at(&root, "e/y", EntryKind::File)),
            Look::Gone
        );
    }

    /// A dry run reads nothing, so it drops nothing.
    #[test]
    fn test_dry_run_reports_nothing_dropped() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("a.txt"), "a");
        let mut opts = CreateOptions::new(&root, dir.path().join("o.pack"), "0.25.0");
        opts.dry_run = true;

        assert!(
            create(&opts)
                .expect("dry run")
                .dropped_during_pack
                .is_empty()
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

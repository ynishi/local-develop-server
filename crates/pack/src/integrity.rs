//! Check an archive against the digests it carries, using nothing but itself.
//!
//! [`crate::inspect::inspect`] reads the head of the archive and stops, so it
//! cannot tell a complete archive from one that was cut off, or copied
//! imperfectly, after its first entry. [`verify_archive`] reads the whole
//! stream: it hashes every payload file as it goes, then compares what it saw
//! with the trailer the writer put at the end (see [`crate::create`]).
//!
//! Neither the source directory nor an extraction is needed — an archive that
//! cannot vouch for itself is useless as a backup, and one that can only be
//! checked against its source is checked at the one moment it is not needed.
//!
//! There are three answers, and the middle one matters:
//!
//! - [`VerifyOutcome::Verified`] — every entry matches its recorded digest.
//! - [`VerifyOutcome::Unverifiable`] — the archive carries nothing to check it
//!   against. An archive written before digests existed is *neither a pass nor
//!   a failure*: nothing is known to be wrong, and nothing can be shown to be
//!   right.
//! - [`VerifyOutcome::Failed`] — something is demonstrably wrong.
//!
//! The order of the checks is what keeps those apart. An archive is read to the
//! very end first, so a copy that was cut short fails as unreadable instead of
//! being mistaken for an old archive with no digests; only a stream that reads
//! cleanly is then judged on what it records.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::attention::{self, Attention, Operation, Outcome};
use crate::create::PAYLOAD_PREFIX;
use crate::error::PackError;
use crate::inspect::{ensure_supported, read_head};
use crate::manifest::{DigestAlgorithm, Manifest};
use crate::record::{PackRecord, TrailerState, TrailerSummary};
use crate::restore::{EntryPlan, entry_plan};
use crate::trailer::{self, MAX_TRAILER_BYTES, TRAILER_NAME, Trailer, TrailerEntry};

/// The result of [`verify_archive`].
#[derive(Debug, Clone)]
pub struct VerifyReport {
    /// The manifest the archive carries, so a caller can say which project the
    /// verdict is about without reading the archive a second time.
    ///
    /// `None` only when the archive is a zstd stream whose very first entry
    /// could not be read — a small archive fits in one compressed block, so
    /// truncating or corrupting it anywhere breaks the head too. That is still
    /// a damaged archive, and is reported as [`VerifyOutcome::Failed`] like any
    /// other, not as an error of the check.
    pub manifest: Option<Manifest>,
    /// What the check concluded.
    pub outcome: VerifyOutcome,
    /// What needs a person's attention, beyond the verdict.
    ///
    /// An archive that cannot be checked says so here
    /// ([`Attention::Unverifiable`]), and one whose trailer was read lists the
    /// paths that vanished while it was being packed: both are things a
    /// "verified" or "unverifiable" verdict alone would not make visible.
    /// Empty when `manifest` is `None`, since there is then nothing to read it
    /// from.
    pub attention: Vec<Attention>,
}

impl VerifyReport {
    /// How the check ended, for a caller that branches on three results.
    ///
    /// [`Outcome::Failure`] only for [`VerifyOutcome::Failed`]; otherwise
    /// [`Outcome::Attention`] when [`Self::attention`] has anything in it. An
    /// archive with nothing to check against is therefore `Attention`, never
    /// `Success` and never `Failure`.
    pub fn outcome(&self) -> Outcome {
        if self.is_failure() {
            Outcome::Failure
        } else {
            Outcome::from_attention(&self.attention)
        }
    }

    /// Whether the archive is demonstrably broken.
    ///
    /// Only [`VerifyOutcome::Failed`] counts. An archive with nothing to check
    /// against is not a failure, and a caller deciding whether to raise an
    /// alarm must not conflate the two.
    pub fn is_failure(&self) -> bool {
        matches!(self.outcome, VerifyOutcome::Failed(_))
    }
}

/// What [`verify_archive`] concluded about an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Every payload entry matched what the archive recorded about it.
    Verified {
        /// Number of payload entries checked (files, directories and links).
        entries: u64,
    },
    /// The archive records nothing it could be checked against.
    Unverifiable(UnverifiableReason),
    /// The archive is incomplete, corrupt, or inconsistent with its own record.
    ///
    /// Carries every problem found, not the first, so one run says everything
    /// there is to fix.
    Failed(Vec<IntegrityProblem>),
}

/// Why an archive could not be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiableReason {
    /// The manifest names no digest and there is no trailer: an archive written
    /// before digests existed.
    NoDigest,
    /// The manifest names a digest this build does not know, so the trailer
    /// cannot be interpreted. A newer lds can check it; this one must not
    /// guess.
    UnknownDigest,
}

/// One way an archive failed its check.
///
/// Every variant is a fact about the archive, not an error of the check itself,
/// so a caller can list them for a person or branch on them.
///
/// Non-exhaustive: a later check adds a problem, and a caller outside this crate
/// needs a catch-all arm so that a problem it has no name for still counts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IntegrityProblem {
    /// The compressed stream or the tar framing could not be read to its end:
    /// truncation, a flipped bit caught by the zstd frame checksum, a damaged
    /// header. Reading stops at the first such error, so nothing after it was
    /// checked.
    Unreadable {
        /// The underlying error, as the reader worded it.
        detail: String,
    },
    /// The manifest announces a digest but no trailer follows the payload. This
    /// is how a copy cut off at an entry boundary shows itself — tar reads a
    /// clean end there as the end of the archive.
    TrailerMissing,
    /// A trailer is present although the manifest names no digest, so the two
    /// parts of the archive disagree about whether it carries a record.
    TrailerWithoutDigest,
    /// The trailer could not be understood.
    TrailerUnparsable {
        /// Why: a parse error, invalid UTF-8, or a size past the reader's
        /// bound.
        detail: String,
    },
    /// The manifest is not the one the trailer was computed over.
    ManifestMismatch,
    /// A file's content does not hash to the recorded digest.
    ContentMismatch {
        /// Path relative to the project root.
        path: String,
    },
    /// An entry is not the kind the trailer recorded (a file where a directory
    /// was written, and so on).
    KindMismatch {
        /// Path relative to the project root.
        path: String,
    },
    /// A symlink points somewhere other than the trailer recorded.
    TargetMismatch {
        /// Path of the link, relative to the project root.
        path: String,
    },
    /// The trailer records an entry that is not in the archive.
    MissingEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// The archive holds an entry the trailer does not record.
    UndeclaredEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// A path appears more than once, so what a restore ends up with depends
    /// on which copy wins.
    DuplicateEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// Something follows the trailer. The trailer is written last, so anything
    /// after it was added by someone else and is not covered by it.
    EntryAfterTrailer {
        /// The entry's path as the archive names it.
        path: String,
    },
    /// Data follows tar's end-of-archive marker. A writer leaves only zero
    /// padding there, so this was appended afterwards, and nothing in the
    /// trailer covers it.
    DataAfterEnd {
        /// Non-zero bytes found after the marker.
        bytes: u64,
    },
    /// An entry of a type a restore would refuse (a device node, a fifo, a hard
    /// link). Kept apart from [`Self::UndeclaredEntry`] because the useful
    /// thing to say about it is what it is, not merely that it is unexpected.
    UnusableEntry {
        /// Path relative to the project root.
        path: String,
        /// What it is, in the words a restore uses for it.
        kind: String,
    },
}

impl fmt::Display for IntegrityProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { detail } => write!(f, "archive cannot be read to its end: {detail}"),
            Self::TrailerMissing => write!(
                f,
                "the manifest records digests but the archive has no trailer (cut short?)"
            ),
            Self::TrailerWithoutDigest => write!(
                f,
                "the archive has a trailer but its manifest records no digest"
            ),
            Self::TrailerUnparsable { detail } => write!(f, "the trailer is unreadable: {detail}"),
            Self::ManifestMismatch => {
                write!(f, "the manifest does not match the digest in the trailer")
            }
            Self::ContentMismatch { path } => write!(f, "content differs from its digest: {path}"),
            Self::KindMismatch { path } => write!(f, "not the kind of entry recorded: {path}"),
            Self::TargetMismatch { path } => {
                write!(f, "symlink target differs from the one recorded: {path}")
            }
            Self::MissingEntry { path } => {
                write!(f, "recorded in the trailer but not in the archive: {path}")
            }
            Self::UndeclaredEntry { path } => {
                write!(f, "in the archive but not recorded in the trailer: {path}")
            }
            Self::DuplicateEntry { path } => write!(f, "appears more than once: {path}"),
            Self::EntryAfterTrailer { path } => write!(f, "follows the trailer: {path}"),
            Self::DataAfterEnd { bytes } => {
                write!(f, "{bytes} non-zero byte(s) follow the end of the archive")
            }
            Self::UnusableEntry { path, kind } => {
                write!(f, "a {kind}, which a pack never contains: {path}")
            }
        }
    }
}

/// Check an archive against its own digests.
///
/// # Arguments
///
/// * `archive` — Path to a `.pack` file. Nothing else is consulted.
///
/// # Returns
///
/// A [`VerifyReport`]. A damaged or truncated archive is a *successful* call
/// that reports [`VerifyOutcome::Failed`] — finding damage is this function's
/// job, not a way for it to fail.
///
/// # Errors
///
/// Only when there is no archive to judge:
///
/// - [`PackError::Io`] if the file cannot be opened, or is not a zstd stream
///   at all. A zstd stream whose first entry cannot be read is a damaged
///   archive and comes back as [`VerifyOutcome::Failed`] with no manifest.
/// - [`PackError::MissingManifest`] if the first entry is not `pack.toml`.
/// - [`PackError::ManifestTooLarge`] / [`PackError::ManifestParse`] for a
///   manifest that cannot be read.
/// - [`PackError::UnsupportedFormat`] for an archive from a newer pack format.
pub fn verify_archive(archive: &Path) -> Result<VerifyReport, PackError> {
    let is_zstd = starts_with_zstd_magic(archive)?;
    let file = File::open(archive)?;
    let decoder = zstd::stream::Decoder::new(file)?;
    let mut tar = tar::Archive::new(decoder);

    // The iterator borrows the archive, so it is consumed inside this block and
    // the decoder can be taken back afterwards.
    let read = {
        let entries = tar.entries();
        match entries.map_err(PackError::from).and_then(|mut entries| {
            let head = read_head(entries.next())?;
            ensure_supported(&head.manifest)?;
            Ok((head, observe(entries)))
        }) {
            Ok(read) => read,
            // A zstd stream whose head cannot be read is a damaged archive, not
            // something other than an archive: say so as a verdict.
            Err(PackError::Io(e)) if is_zstd => {
                return Ok(VerifyReport {
                    manifest: None,
                    outcome: VerifyOutcome::Failed(vec![IntegrityProblem::Unreadable {
                        detail: format!("reading the manifest: {e}"),
                    }]),
                    attention: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        }
    };
    let (head, observed) = read;
    let manifest = head.manifest;

    let mut observed = match observed {
        Ok(observed) => observed,
        Err(detail) => {
            return Ok(failed(
                manifest,
                vec![IntegrityProblem::Unreadable { detail }],
            ));
        }
    };

    // tar stops at its end-of-archive marker, which leaves the rest of the zstd
    // stream unread. A missing final block or a bad frame checksum only shows
    // when the decoder is run to its end — and so does anything appended after
    // the marker, which the trailer does not vouch for.
    let mut decoder = tar.into_inner();
    match count_nonzero_to_end(&mut decoder) {
        Err(e) => {
            // The tar stream was read to its end, so the trailer was seen: what
            // it says about paths dropped while packing still belongs on the
            // attention list, even though the archive fails.
            let trailer = observed
                .trailer
                .take()
                .and_then(|raw| parse_trailer(raw).ok())
                .map_or(TrailerState::NotRead, |t| {
                    TrailerState::Read(TrailerSummary::from(&t))
                });
            return Ok(report_for(
                manifest,
                VerifyOutcome::Failed(vec![IntegrityProblem::Unreadable {
                    detail: e.to_string(),
                }]),
                trailer,
            ));
        }
        Ok(0) => {}
        Ok(bytes) => observed.data_after_end = bytes,
    }

    // The stream is whole. Only now is the absence of a record meaningful.
    //
    // Alongside the verdict goes what was seen of the trailer, because the
    // attention list is built from it: a trailer that was understood can say
    // that paths vanished while the archive was written.
    let (outcome, trailer_state) = match (manifest.digest, observed.trailer.take()) {
        (None, None) => (
            VerifyOutcome::Unverifiable(UnverifiableReason::NoDigest),
            TrailerState::Absent,
        ),
        (Some(DigestAlgorithm::Unknown), raw) => (
            VerifyOutcome::Unverifiable(UnverifiableReason::UnknownDigest),
            // Present but written in a format this build cannot interpret.
            if raw.is_some() {
                TrailerState::NotRead
            } else {
                TrailerState::Absent
            },
        ),
        (None, Some(_)) => (
            VerifyOutcome::Failed(vec![IntegrityProblem::TrailerWithoutDigest]),
            TrailerState::NotRead,
        ),
        (Some(DigestAlgorithm::Sha256), None) => (
            VerifyOutcome::Failed(vec![IntegrityProblem::TrailerMissing]),
            TrailerState::Absent,
        ),
        (Some(DigestAlgorithm::Sha256), Some(raw)) => match parse_trailer(raw) {
            Ok(trailer) => {
                let problems = compare(&head.text, &trailer, &observed);
                let outcome = if problems.is_empty() {
                    VerifyOutcome::Verified {
                        entries: trailer.entries.len() as u64,
                    }
                } else {
                    VerifyOutcome::Failed(problems)
                };
                (outcome, TrailerState::Read(TrailerSummary::from(&trailer)))
            }
            Err(problem) => {
                // Without a trailer there is nothing to compare, but the
                // framing problems are still facts about the archive.
                let mut problems = vec![problem];
                problems.extend(observed.after_trailer_problems());
                (VerifyOutcome::Failed(problems), TrailerState::NotRead)
            }
        },
    };

    Ok(report_for(manifest, outcome, trailer_state))
}

/// Assemble a report, deriving its attention list from the verdict and the
/// trailer that was read.
fn report_for(manifest: Manifest, outcome: VerifyOutcome, trailer: TrailerState) -> VerifyReport {
    let record = PackRecord {
        head: manifest,
        trailer,
    };
    let mut attention = Vec::new();
    if let VerifyOutcome::Unverifiable(reason) = &outcome {
        attention.push(Attention::Unverifiable { reason: *reason });
    }
    attention.extend(attention::of_record(&record, Operation::Verify));
    VerifyReport {
        manifest: Some(record.head),
        outcome,
        attention,
    }
}

fn failed(manifest: Manifest, problems: Vec<IntegrityProblem>) -> VerifyReport {
    // The stream broke before the trailer: nothing of it was read.
    report_for(
        manifest,
        VerifyOutcome::Failed(problems),
        TrailerState::NotRead,
    )
}

/// The four bytes every zstd frame begins with.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Whether the file begins like a zstd stream.
///
/// Decides whether an unreadable head means "a damaged archive" (a verdict) or
/// "not an archive" (an error): only the former is this check's to report.
fn starts_with_zstd_magic(archive: &Path) -> Result<bool, PackError> {
    let mut magic = [0u8; 4];
    let mut file = File::open(archive)?;
    match file.read_exact(&mut magic) {
        Ok(()) => Ok(magic == ZSTD_MAGIC),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Read a stream to its end, counting the bytes that are not zero.
///
/// After tar's end-of-archive marker a writer leaves only zero padding, so any
/// other byte there was added after the archive was written.
fn count_nonzero_to_end<R: Read>(reader: &mut R) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut nonzero = 0u64;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(nonzero),
            Ok(n) => nonzero += buf[..n].iter().filter(|b| **b != 0).count() as u64,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// What one payload entry turned out to be, as read.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// A regular file and the SHA-256 of its content.
    File {
        sha256: String,
    },
    Dir,
    Symlink {
        target: String,
    },
    /// An entry a restore would refuse; already reported as unusable.
    Unusable,
}

/// The trailer entry as read, before it is parsed.
enum RawTrailer {
    Bytes(Vec<u8>),
    TooLarge,
}

/// Everything one pass over the archive saw after the manifest.
#[derive(Default)]
struct Observed {
    /// Payload entries in archive order, each path once.
    entries: Vec<(String, Seen)>,
    /// Paths that appeared more than once.
    duplicates: Vec<String>,
    /// Entries a restore would refuse.
    unusable: Vec<IntegrityProblem>,
    /// The trailer entry, if the archive had one.
    trailer: Option<RawTrailer>,
    /// Names of entries that came after the trailer.
    after_trailer: Vec<String>,
    /// Non-zero bytes found after tar's end-of-archive marker.
    data_after_end: u64,
}

impl Observed {
    fn after_trailer_problems(&self) -> impl Iterator<Item = IntegrityProblem> + '_ {
        self.after_trailer
            .iter()
            .map(|path| IntegrityProblem::EntryAfterTrailer { path: path.clone() })
            .chain(
                (self.data_after_end > 0).then_some(IntegrityProblem::DataAfterEnd {
                    bytes: self.data_after_end,
                }),
            )
    }
}

/// Read every remaining entry, hashing payload files.
///
/// The error is the text of whatever stopped the read; the caller turns it into
/// [`IntegrityProblem::Unreadable`]. Entries outside `payload/` other than the
/// trailer are ignored, as restore ignores them: they are not part of what a
/// restore would put on disk, so they are not part of what the trailer vouches
/// for.
fn observe<R: Read>(entries: tar::Entries<'_, R>) -> Result<Observed, String> {
    let prefix = format!("{PAYLOAD_PREFIX}/");
    let mut observed = Observed::default();
    let mut seen_paths: HashSet<String> = HashSet::new();

    for entry in entries {
        let mut entry = entry.map_err(|e| format!("reading an archive entry: {e}"))?;
        let name = entry
            .path()
            .map_err(|e| format!("reading an entry name: {e}"))?
            .to_string_lossy()
            .into_owned();

        if observed.trailer.is_some() {
            observed.after_trailer.push(name);
            continue;
        }
        if name == TRAILER_NAME {
            observed.trailer = Some(read_trailer_bytes(&mut entry)?);
            continue;
        }
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let rel = rest.trim_end_matches('/');
        if rel.is_empty() {
            continue;
        }
        let rel = rel.to_string();

        let entry_type = entry.header().entry_type();
        let seen = match entry_plan(entry_type) {
            EntryPlan::Extract => match entry_type {
                tar::EntryType::Directory => Seen::Dir,
                tar::EntryType::Symlink => {
                    let target = entry
                        .link_name()
                        .map_err(|e| format!("reading the target of {rel}: {e}"))?
                        .map(|t| t.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    Seen::Symlink { target }
                }
                _ => Seen::File {
                    sha256: hash_entry(&mut entry)
                        .map_err(|e| format!("reading the content of {rel}: {e}"))?,
                },
            },
            EntryPlan::HardLink => {
                observed.unusable.push(IntegrityProblem::UnusableEntry {
                    path: rel.clone(),
                    kind: "hard link".to_string(),
                });
                Seen::Unusable
            }
            EntryPlan::Refuse(kind) => {
                observed.unusable.push(IntegrityProblem::UnusableEntry {
                    path: rel.clone(),
                    kind: kind.to_string(),
                });
                Seen::Unusable
            }
        };

        if seen_paths.insert(rel.clone()) {
            observed.entries.push((rel, seen));
        } else {
            observed.duplicates.push(rel);
        }
    }
    Ok(observed)
}

/// SHA-256 of an entry's content, read in fixed-size pieces.
fn hash_entry<R: Read>(entry: &mut R) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match entry.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(trailer::hex_lower(&hasher.finalize()))
}

/// Read the trailer entry's bytes, bounded.
fn read_trailer_bytes<R: Read>(entry: &mut R) -> Result<RawTrailer, String> {
    let mut bytes = Vec::new();
    // One byte past the limit, so an oversized trailer is detected by having
    // read it rather than by believing the declared size.
    entry
        .take(MAX_TRAILER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("reading the trailer: {e}"))?;
    if bytes.len() as u64 > MAX_TRAILER_BYTES {
        return Ok(RawTrailer::TooLarge);
    }
    Ok(RawTrailer::Bytes(bytes))
}

/// Turn the trailer entry's bytes into a [`Trailer`].
fn parse_trailer(raw: RawTrailer) -> Result<Trailer, IntegrityProblem> {
    let unparsable = |detail: String| IntegrityProblem::TrailerUnparsable { detail };
    let bytes = match raw {
        RawTrailer::Bytes(bytes) => bytes,
        RawTrailer::TooLarge => {
            return Err(unparsable(format!(
                "larger than the {MAX_TRAILER_BYTES} byte limit"
            )));
        }
    };
    let text = String::from_utf8(bytes).map_err(|e| unparsable(e.to_string()))?;
    Trailer::from_toml(&text).map_err(|e| unparsable(e.to_string()))
}

/// Compare what the archive held with what its trailer recorded.
///
/// Problems come out in a fixed order — manifest, then archive entries in
/// archive order, then recorded entries the archive lacks, then anything after
/// the trailer — so two runs on the same archive print the same report.
fn compare(manifest_text: &str, trailer: &Trailer, observed: &Observed) -> Vec<IntegrityProblem> {
    let mut problems = Vec::new();

    if trailer::sha256_hex(manifest_text.as_bytes()) != trailer.manifest_sha256 {
        problems.push(IntegrityProblem::ManifestMismatch);
    }
    problems.extend(observed.unusable.iter().cloned());

    let mut recorded: HashMap<&str, &TrailerEntry> = HashMap::new();
    for entry in &trailer.entries {
        if recorded.insert(entry.path(), entry).is_some() {
            problems.push(IntegrityProblem::DuplicateEntry {
                path: entry.path().to_string(),
            });
        }
    }
    for path in &observed.duplicates {
        problems.push(IntegrityProblem::DuplicateEntry { path: path.clone() });
    }

    for (path, seen) in &observed.entries {
        let path = path.clone();
        match (recorded.get(path.as_str()), seen) {
            (None, Seen::Unusable) => {}
            (None, _) => problems.push(IntegrityProblem::UndeclaredEntry { path }),
            (Some(TrailerEntry::File { sha256, .. }), Seen::File { sha256: actual }) => {
                if sha256 != actual {
                    problems.push(IntegrityProblem::ContentMismatch { path });
                }
            }
            (Some(TrailerEntry::Dir { .. }), Seen::Dir) => {}
            // Already reported as unusable; a kind mismatch would say it twice.
            (Some(_), Seen::Unusable) => {}
            (Some(TrailerEntry::Symlink { target, .. }), Seen::Symlink { target: actual }) => {
                if normalize_link_target(target) != normalize_link_target(actual) {
                    problems.push(IntegrityProblem::TargetMismatch { path });
                }
            }
            (Some(_), _) => problems.push(IntegrityProblem::KindMismatch { path }),
        }
    }

    let present: HashSet<&str> = observed.entries.iter().map(|(p, _)| p.as_str()).collect();
    for entry in &trailer.entries {
        if !present.contains(entry.path()) {
            problems.push(IntegrityProblem::MissingEntry {
                path: entry.path().to_string(),
            });
        }
    }

    problems.extend(observed.after_trailer_problems());
    problems
}

/// A symlink target in the form tar stores it.
///
/// The writer records the target exactly as `read_link` returned it, but tar
/// canonicalizes a link name that fits in the header (`a//b` and `a/./b` become
/// `a/b`) while a long one goes into a GNU long-link entry verbatim. Comparing
/// the component sequence makes both sides agree without hiding a real change
/// of target. A trailing slash is kept, as tar keeps it.
fn normalize_link_target(target: &str) -> String {
    let path = Path::new(target);
    let mut out = path
        .components()
        .collect::<std::path::PathBuf>()
        .to_string_lossy()
        .into_owned();
    if target.ends_with('/') && !out.ends_with('/') {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create::{CreateOptions, create};
    use crate::inspect;
    use crate::manifest::{PACK_FORMAT_VERSION, Stats};
    use crate::restore::{RestoreOptions, restore};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Deterministic filler that does not compress, so the archive spans several
    /// zstd blocks and damage can land after the head.
    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    }

    /// Pack a small project and return the archive path.
    fn packed(dir: &Path) -> PathBuf {
        let root = dir.join("proj");
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/main.rs"), "fn main() {}").expect("write");
        fs::write(root.join("big.bin"), noise(600_000, 7)).expect("write");
        fs::write(root.join("big2.bin"), noise(300_000, 9)).expect("write");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/main.rs", root.join("link")).expect("symlink");
        let out = dir.join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");
        out
    }

    fn outcome(archive: &Path) -> VerifyOutcome {
        verify_archive(archive).expect("verify").outcome
    }

    fn manifest_with(digest: Option<DigestAlgorithm>) -> Manifest {
        Manifest {
            format_version: PACK_FORMAT_VERSION,
            created_at: "2026-11-28T00:00:00Z".to_string(),
            source_root: "/tmp/proj".to_string(),
            project_name: "proj".to_string(),
            lds_version: "0.25.0".to_string(),
            digest,
            stats: Stats::default(),
            no_link_report_applied: Vec::new(),
            kept_over_secret: Vec::new(),
            skipped_cache: Vec::new(),
            skipped_secret: Vec::new(),
            skipped_noise: Vec::new(),
            skipped_special: Vec::new(),
            symlinks: Vec::new(),
            worktrees: Vec::new(),
            worktree_of: None,
            command_line_rules: Default::default(),
        }
    }

    /// Write a zstd+tar archive by hand: the manifest text, payload files, and
    /// optionally a trailer text, in that order.
    fn hand_built(
        path: &Path,
        manifest_text: &str,
        files: &[(&str, &[u8])],
        trailer_text: Option<&str>,
    ) {
        let file = fs::File::create(path).expect("create");
        let mut encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        encoder.include_checksum(true).expect("checksum");
        let mut builder = tar::Builder::new(encoder);
        let mut add = |name: &str, body: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body)
                .expect("append");
        };
        add("pack.toml", manifest_text.as_bytes());
        for (name, body) in files {
            add(&format!("payload/{name}"), body);
        }
        if let Some(text) = trailer_text {
            add("pack.trailer.toml", text.as_bytes());
        }
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");
    }

    /// A trailer that truthfully describes `files`.
    fn trailer_for(manifest_text: &str, files: &[(&str, &[u8])]) -> Trailer {
        Trailer {
            manifest_sha256: trailer::sha256_hex(manifest_text.as_bytes()),
            entries: files
                .iter()
                .map(|(name, body)| TrailerEntry::File {
                    path: (*name).to_string(),
                    sha256: trailer::sha256_hex(body),
                })
                .collect(),
            written: Stats::default(),
            changed_during_pack: Vec::new(),
            dropped_during_pack: Vec::new(),
        }
    }

    /// A freshly created archive verifies, and counts every payload entry.
    #[test]
    fn test_created_archive_verifies() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());

        let report = verify_archive(&out).expect("verify");
        let payload = inspect::list_payload_paths(&out).expect("list");

        assert_eq!(
            report.outcome,
            VerifyOutcome::Verified {
                entries: payload.len() as u64
            }
        );
        assert!(!report.is_failure());
        assert_eq!(
            report.manifest.expect("manifest").digest,
            Some(DigestAlgorithm::Sha256)
        );
    }

    /// A link target tar canonicalizes on the way in (`a//b`, `a/./b`) still
    /// verifies against the target the writer recorded.
    #[cfg(unix)]
    #[test]
    fn test_non_canonical_symlink_target_verifies() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/main.rs"), "fn main() {}").expect("write");
        std::os::unix::fs::symlink("src//main.rs", root.join("l1")).expect("symlink");
        std::os::unix::fs::symlink("src/./main.rs", root.join("l2")).expect("symlink");
        std::os::unix::fs::symlink("src/", root.join("l3")).expect("symlink");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");

        let outcome = outcome(&out);
        assert!(
            matches!(outcome, VerifyOutcome::Verified { .. }),
            "a fresh archive must verify, got {outcome:?}"
        );
    }

    /// The trailer is not a payload path, and the archive still restores.
    #[test]
    fn test_created_archive_still_restores_and_lists() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());

        let payload = inspect::list_payload_paths(&out).expect("list");
        assert!(payload.iter().any(|p| p == "src/main.rs"));
        assert!(
            !payload.iter().any(|p| p.contains("trailer")),
            "the trailer must not be listed as payload: {payload:?}"
        );

        let dest = dir.path().join("restored");
        restore(&RestoreOptions::new(&out, &dest)).expect("restore");
        assert_eq!(
            fs::read_to_string(dest.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
        assert!(!dest.join("pack.trailer.toml").exists());
    }

    /// One flipped byte in the compressed stream is a failure, not a pass.
    #[test]
    fn test_flipped_byte_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());
        let mut bytes = fs::read(&out).expect("read");
        let at = bytes.len() * 3 / 4;
        bytes[at] ^= 0x55;
        fs::write(&out, &bytes).expect("write");

        let outcome = outcome(&out);
        assert!(
            matches!(&outcome, VerifyOutcome::Failed(problems) if !problems.is_empty()),
            "a corrupted archive must fail, got {outcome:?}"
        );
    }

    /// An archive with its tail missing fails: the end of the compressed stream
    /// (and the trailer before it) is gone.
    #[test]
    fn test_truncated_archive_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());
        let mut bytes = fs::read(&out).expect("read");
        bytes.truncate(bytes.len() - 20);
        fs::write(&out, &bytes).expect("write");

        let outcome = outcome(&out);
        assert!(
            matches!(&outcome, VerifyOutcome::Failed(problems) if !problems.is_empty()),
            "a truncated archive must fail, got {outcome:?}"
        );
    }

    /// A cut at an entry boundary reads cleanly as far as tar and zstd are
    /// concerned; only the missing trailer gives it away.
    #[test]
    fn test_digest_without_trailer_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("cut.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        hand_built(&out, &manifest, &[("a.txt", b"hello")], None);

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("an archive that announces digests and has no trailer must fail");
        };
        assert!(problems.contains(&IntegrityProblem::TrailerMissing));
    }

    /// An archive in the shape v0.24.1 wrote is neither a pass nor a failure,
    /// and everything else still works on it.
    #[test]
    fn test_old_archive_is_unverifiable_but_usable() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("old.pack");
        let manifest = manifest_with(None).to_toml().expect("toml");
        assert!(!manifest.contains("digest"));
        hand_built(&out, &manifest, &[("a.txt", b"hello")], None);

        let report = verify_archive(&out).expect("verify");
        assert_eq!(
            report.outcome,
            VerifyOutcome::Unverifiable(UnverifiableReason::NoDigest)
        );
        assert!(!report.is_failure());

        assert_eq!(
            inspect::inspect(&out).expect("inspect").project_name,
            "proj"
        );
        let dest = dir.path().join("restored");
        restore(&RestoreOptions::new(&out, &dest)).expect("restore");
        assert_eq!(
            fs::read_to_string(dest.join("a.txt")).expect("read"),
            "hello"
        );
    }

    /// A digest this build does not know cannot be checked, and is not a failure.
    #[test]
    fn test_unknown_digest_is_unverifiable() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("future.pack");
        let manifest = format!(
            "digest = \"blake3\"\n{}",
            manifest_with(None).to_toml().expect("toml")
        );
        hand_built(&out, &manifest, &[("a.txt", b"hello")], None);

        assert_eq!(
            outcome(&out),
            VerifyOutcome::Unverifiable(UnverifiableReason::UnknownDigest)
        );
    }

    /// A trailer in an archive whose manifest names no digest is inconsistent.
    #[test]
    fn test_trailer_without_digest_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("odd.pack");
        let manifest = manifest_with(None).to_toml().expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello")];
        let trailer = trailer_for(&manifest, files).to_toml().expect("toml");
        hand_built(&out, &manifest, files, Some(&trailer));

        assert_eq!(
            outcome(&out),
            VerifyOutcome::Failed(vec![IntegrityProblem::TrailerWithoutDigest])
        );
    }

    /// A hand-built archive whose trailer is truthful verifies.
    #[test]
    fn test_hand_built_with_truthful_trailer_verifies() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("ok.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello"), ("b.txt", b"world")];
        let trailer = trailer_for(&manifest, files).to_toml().expect("toml");
        hand_built(&out, &manifest, files, Some(&trailer));

        assert_eq!(outcome(&out), VerifyOutcome::Verified { entries: 2 });
    }

    /// A path the trailer lists as dropped is absent from its entries and from
    /// the archive, and the archive still verifies: the record explains the
    /// absence, and there is nothing for verification to find missing.
    #[test]
    fn test_archive_with_a_dropped_entry_verifies() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("dropped.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello")];
        let mut trailer = trailer_for(&manifest, files);
        trailer.dropped_during_pack = vec![
            crate::trailer::DroppedRecord {
                path: "gone.txt".to_string(),
                cause: crate::trailer::DropCause::Vanished,
            },
            crate::trailer::DroppedRecord {
                path: "d/x".to_string(),
                cause: crate::trailer::DropCause::AncestorNotADirectory {
                    ancestor: "d".to_string(),
                },
            },
        ];
        hand_built(
            &out,
            &manifest,
            files,
            Some(&trailer.to_toml().expect("toml")),
        );

        assert_eq!(outcome(&out), VerifyOutcome::Verified { entries: 1 });
    }

    /// A verified archive with nothing to look at is a plain success.
    #[test]
    fn test_clean_verified_archive_is_success() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());

        let report = verify_archive(&out).expect("verify");
        assert!(report.attention.is_empty(), "{:?}", report.attention);
        assert_eq!(report.outcome(), Outcome::Success);
    }

    /// Verified is not the same as nothing to attend to: the trailer's list of
    /// paths that vanished while packing shows up beside a passing verdict.
    #[test]
    fn test_verified_archive_still_lists_dropped_paths() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("dropped.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello")];
        let mut trailer = trailer_for(&manifest, files);
        trailer.dropped_during_pack = vec![crate::trailer::DroppedRecord {
            path: "gone.txt".to_string(),
            cause: crate::trailer::DropCause::Vanished,
        }];
        hand_built(
            &out,
            &manifest,
            files,
            Some(&trailer.to_toml().expect("toml")),
        );

        let report = verify_archive(&out).expect("verify");
        assert_eq!(report.outcome, VerifyOutcome::Verified { entries: 1 });
        assert_eq!(
            report.attention,
            vec![Attention::DroppedDuringPack {
                path: "gone.txt".to_string(),
                cause: crate::trailer::DropCause::Vanished,
            }],
            "verify gets the trailer's dropped items and nothing else"
        );
        assert_eq!(report.outcome(), Outcome::Attention);
    }

    /// An archive with nothing to check against is attention — not success, and
    /// not failure — whichever way it cannot be checked.
    #[test]
    fn test_unverifiable_archive_is_attention() {
        let dir = TempDir::new().expect("tempdir");
        let old = dir.path().join("old.pack");
        hand_built(
            &old,
            &manifest_with(None).to_toml().expect("toml"),
            &[("a.txt", b"hello")],
            None,
        );
        let report = verify_archive(&old).expect("verify");
        assert_eq!(
            report.attention,
            vec![Attention::Unverifiable {
                reason: UnverifiableReason::NoDigest
            }]
        );
        assert_eq!(report.outcome(), Outcome::Attention);

        let future = dir.path().join("future.pack");
        let manifest = format!(
            "digest = \"blake3\"\n{}",
            manifest_with(None).to_toml().expect("toml")
        );
        hand_built(&future, &manifest, &[("a.txt", b"hello")], None);
        let report = verify_archive(&future).expect("verify");
        assert_eq!(
            report.attention,
            vec![Attention::Unverifiable {
                reason: UnverifiableReason::UnknownDigest
            }]
        );
        assert_eq!(report.outcome(), Outcome::Attention);
    }

    /// A broken archive is a failure, whatever else is on the attention list,
    /// and one too damaged to read its manifest has no list at all.
    #[test]
    fn test_failed_archive_is_failure() {
        let dir = TempDir::new().expect("tempdir");
        let out = packed(dir.path());
        let mut bytes = fs::read(&out).expect("read");
        let cut = bytes.len() / 2;
        bytes.truncate(cut);
        fs::write(&out, &bytes).expect("write");

        let report = verify_archive(&out).expect("verify");
        assert!(report.is_failure());
        assert_eq!(report.outcome(), Outcome::Failure);

        let tiny = dir.path().join("tiny.pack");
        let mut bytes = fs::read(&out).expect("read");
        bytes.truncate(8);
        fs::write(&tiny, &bytes).expect("write");
        let report = verify_archive(&tiny).expect("verify");
        assert!(report.manifest.is_none());
        assert!(report.attention.is_empty());
        assert_eq!(report.outcome(), Outcome::Failure);
    }

    /// A file whose content differs from the trailer's digest is named.
    #[test]
    fn test_content_mismatch_names_the_path() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("bad.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let recorded: &[(&str, &[u8])] = &[("a.txt", b"hello"), ("b.txt", b"world")];
        let trailer = trailer_for(&manifest, recorded).to_toml().expect("toml");
        // The archive holds different bytes for b.txt than the trailer hashed.
        let actual: &[(&str, &[u8])] = &[("a.txt", b"hello"), ("b.txt", b"w0rld")];
        hand_built(&out, &manifest, actual, Some(&trailer));

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("a content mismatch must fail");
        };
        assert_eq!(
            problems,
            vec![IntegrityProblem::ContentMismatch {
                path: "b.txt".to_string()
            }]
        );
    }

    /// A manifest edited after the trailer was computed is caught.
    #[test]
    fn test_manifest_mismatch_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("edited.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello")];
        let trailer = trailer_for(&manifest, files).to_toml().expect("toml");
        let edited = manifest.replace("/tmp/proj", "/tmp/other");
        hand_built(&out, &edited, files, Some(&trailer));

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("an edited manifest must fail");
        };
        assert!(problems.contains(&IntegrityProblem::ManifestMismatch));
    }

    /// Entries missing from, undeclared by, duplicated in and appended after the
    /// trailer are each named.
    #[test]
    fn test_structural_problems_are_named() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("odd.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let recorded: &[(&str, &[u8])] = &[("a.txt", b"hello"), ("gone.txt", b"x")];
        let trailer = trailer_for(&manifest, recorded).to_toml().expect("toml");

        // a.txt twice, extra.txt undeclared, gone.txt absent, then an entry
        // after the trailer.
        let file = fs::File::create(&out).expect("create");
        let mut encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        encoder.include_checksum(true).expect("checksum");
        let mut builder = tar::Builder::new(encoder);
        for (name, body) in [
            ("pack.toml", manifest.as_bytes()),
            ("payload/a.txt", b"hello".as_slice()),
            ("payload/a.txt", b"hello".as_slice()),
            ("payload/extra.txt", b"e".as_slice()),
            ("pack.trailer.toml", trailer.as_bytes()),
            ("payload/late.txt", b"l".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body)
                .expect("append");
        }
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("structural problems must fail");
        };
        assert!(problems.contains(&IntegrityProblem::DuplicateEntry {
            path: "a.txt".to_string()
        }));
        assert!(problems.contains(&IntegrityProblem::UndeclaredEntry {
            path: "extra.txt".to_string()
        }));
        assert!(problems.contains(&IntegrityProblem::MissingEntry {
            path: "gone.txt".to_string()
        }));
        assert!(problems.contains(&IntegrityProblem::EntryAfterTrailer {
            path: "payload/late.txt".to_string()
        }));
    }

    /// A small archive fits in one zstd block, so cutting it short breaks the
    /// head as well. That is still a damaged archive — a verdict, not an error.
    #[test]
    fn test_truncated_small_archive_fails_as_a_verdict() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("a.txt"), "hi").expect("write");
        let out = dir.path().join("small.pack");
        create(&CreateOptions::new(&root, &out, "0.25.0")).expect("create");
        let bytes = fs::read(&out).expect("read");
        fs::write(&out, &bytes[..bytes.len() - 20]).expect("truncate");

        let report = verify_archive(&out).expect("a damaged archive is a verdict");
        assert!(report.is_failure(), "got {:?}", report.outcome);
        assert!(
            report.manifest.is_none(),
            "the head could not be read, so there is no manifest to report"
        );
    }

    /// Data appended after tar's end-of-archive marker is not covered by the
    /// trailer, and is reported.
    #[test]
    fn test_data_after_the_end_marker_fails() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("appended.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let files: &[(&str, &[u8])] = &[("a.txt", b"hello")];
        let trailer = trailer_for(&manifest, files).to_toml().expect("toml");

        let file = fs::File::create(&out).expect("create");
        let mut encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        encoder.include_checksum(true).expect("checksum");
        let mut builder = tar::Builder::new(encoder);
        for (name, body) in [
            ("pack.toml", manifest.as_bytes()),
            ("payload/a.txt", b"hello".as_slice()),
            ("pack.trailer.toml", trailer.as_bytes()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body)
                .expect("append");
        }
        let mut encoder = builder.into_inner().expect("into_inner");
        std::io::Write::write_all(&mut encoder, b"appended after the end").expect("append");
        encoder.finish().expect("finish");

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("appended data must fail");
        };
        assert!(
            problems
                .iter()
                .any(|p| matches!(p, IntegrityProblem::DataAfterEnd { .. })),
            "got {problems:?}"
        );
    }

    /// An unusable entry that the trailer records as a file is reported once,
    /// as unusable — not again as a kind mismatch.
    #[test]
    fn test_unusable_entry_is_reported_once() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("fifo.pack");
        let manifest = manifest_with(Some(DigestAlgorithm::Sha256))
            .to_toml()
            .expect("toml");
        let trailer = trailer_for(&manifest, &[("p", b"")])
            .to_toml()
            .expect("toml");

        let file = fs::File::create(&out).expect("create");
        let mut encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        encoder.include_checksum(true).expect("checksum");
        let mut builder = tar::Builder::new(encoder);
        let mut add = |name: &str, body: &[u8], kind: tar::EntryType| {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(kind);
            header.set_cksum();
            builder
                .append_data(&mut header, name, body)
                .expect("append");
        };
        add("pack.toml", manifest.as_bytes(), tar::EntryType::Regular);
        add("payload/p", b"", tar::EntryType::Fifo);
        add(
            "pack.trailer.toml",
            trailer.as_bytes(),
            tar::EntryType::Regular,
        );
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");

        let VerifyOutcome::Failed(problems) = outcome(&out) else {
            panic!("a fifo entry must fail");
        };
        let about_p: Vec<&IntegrityProblem> = problems
            .iter()
            .filter(|p| {
                matches!(
                    p,
                    IntegrityProblem::UnusableEntry { path, .. }
                        | IntegrityProblem::KindMismatch { path }
                        if path == "p"
                )
            })
            .collect();
        assert_eq!(about_p.len(), 1, "got {problems:?}");
        assert!(matches!(about_p[0], IntegrityProblem::UnusableEntry { .. }));
    }

    /// Something that is not a pack is an error, not a verdict.
    #[test]
    fn test_non_archive_is_an_error() {
        let dir = TempDir::new().expect("tempdir");
        let bogus = dir.path().join("not.pack");
        fs::write(&bogus, b"definitely not zstd").expect("write");
        assert!(verify_archive(&bogus).is_err());
        assert!(verify_archive(&dir.path().join("missing.pack")).is_err());
    }

    /// An archive whose first entry is not the manifest is refused outright.
    #[test]
    fn test_missing_manifest_is_an_error() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("hand.pack");
        let file = fs::File::create(&out).expect("create");
        let encoder = zstd::stream::Encoder::new(file, 1).expect("encoder");
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "payload/a.txt", &b"x"[..])
            .expect("append");
        builder
            .into_inner()
            .expect("into_inner")
            .finish()
            .expect("finish");

        assert!(matches!(
            verify_archive(&out),
            Err(PackError::MissingManifest)
        ));
    }

    /// An archive from a newer pack format is refused rather than guessed at.
    #[test]
    fn test_newer_format_is_an_error() {
        let dir = TempDir::new().expect("tempdir");
        let out = dir.path().join("new.pack");
        let mut manifest = manifest_with(Some(DigestAlgorithm::Sha256));
        manifest.format_version = PACK_FORMAT_VERSION + 1;
        hand_built(&out, &manifest.to_toml().expect("toml"), &[], None);

        assert!(matches!(
            verify_archive(&out),
            Err(PackError::UnsupportedFormat { .. })
        ));
    }
}

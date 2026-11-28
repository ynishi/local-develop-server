//! Restore a pack into a directory, then repair what a plain extract leaves
//! broken and report what the pack could not carry.
//!
//! Two things survive extraction only with help:
//!
//! - **worktree pointers.** A registered worktree is wired with two absolute
//!   paths — `.git/worktrees/<name>/gitdir` names the worktree's `.git` file,
//!   and that file names the admin directory back. Both still point at the
//!   machine the pack came from, so they are rewritten here. When the worktree
//!   lives *beside* the project rather than inside it, those two paths are in
//!   two different packs; the pair is wired up once both have been restored,
//!   in whichever order that happens.
//! - **symlinks leaving the project.** They are restored verbatim; the ones
//!   whose targets do not exist on this machine are reported rather than
//!   silently left broken.
//!
//! Restoring over an existing directory requires `force`, and that flag means
//! *overwrite*, not *wipe*: files already present that the pack does not carry
//! survive the restore. Nothing is deleted on the operator's behalf.
//!
//! One thing is deliberately *not* done: a hard link entry is reported and left
//! uncreated, with the command that would create it. See [`HardLinkRecord`].
//!
//! Everything the archive says about where things go is checked before any of
//! it is joined onto the destination. Entry names and manifest paths are the
//! same kind of claim, and both go through `Contained`, which cannot hold a
//! path that leaves the destination. What may be written is then decided by one
//! exhaustive match per question — [`EntryPlan`] for an entry's type, `Wiring`
//! for a worktree's layout — so a shape nobody has thought about yet is refused
//! rather than falling through to a write.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use glob::{MatchOptions, Pattern};
use serde::Serialize;

use crate::attention::{self, Attention, Operation, Outcome};
use crate::contained::Contained;
use crate::create::PAYLOAD_PREFIX;
use crate::error::PackError;
use crate::inspect::Payload;
use crate::manifest::{
    CacheRecord, Manifest, SkipRecord, SymlinkRecord, WorktreeOrigin, WorktreeRecord,
};
use crate::record::{PackRecord, TrailerState, read_trailer_state};
use crate::scan::canonicalize_or;
use crate::trailer::{ChangedRecord, DroppedRecord, TRAILER_NAME};

/// Which part of an archive a restore is for.
///
/// A two-case enum rather than a list that happens to be empty: "restore
/// everything" and "restore what these patterns name" are different requests,
/// and a selection that matched nothing must not quietly turn into the first.
///
/// Patterns are globs over paths relative to the project root, written with `/`.
/// `*` and `?` stay within one path component; `**` crosses components. A pattern
/// that names a directory selects everything under it, so `src` and `src/**`
/// choose the same entries. A trailing `/` and a leading `./` are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// The whole archive.
    All,
    /// Only the entries these patterns select.
    Only(Patterns),
}

/// The compiled patterns of a partial [`Selection`].
///
/// Built only through [`Selection::only`], so a value of this type always holds
/// patterns that compiled and at least one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patterns {
    /// What the caller wrote, in the order given.
    raw: Vec<String>,
    /// `raw`, normalized and compiled; same length, same order.
    compiled: Vec<Pattern>,
}

/// `*` does not cross a `/`; every other option is the `glob` default.
const MATCH_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// A pattern as it is matched: no leading `./`, no trailing `/`.
fn normalize_pattern(raw: &str) -> &str {
    raw.trim_start_matches("./").trim_end_matches('/')
}

impl Selection {
    /// Select the entries `patterns` name; an empty slice selects everything.
    ///
    /// # Errors
    ///
    /// [`PackError::BadPattern`] naming the first pattern that is not a valid
    /// glob.
    pub fn only(patterns: &[String]) -> Result<Self, PackError> {
        if patterns.is_empty() {
            return Ok(Self::All);
        }
        let compiled = patterns
            .iter()
            .map(|raw| {
                Pattern::new(normalize_pattern(raw)).map_err(|e| PackError::BadPattern {
                    pattern: raw.clone(),
                    message: e.to_string(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::Only(Patterns {
            raw: patterns.to_vec(),
            compiled,
        }))
    }

    /// Whether the entry at `rel` (relative to the project root, `/`-separated)
    /// is selected: it matches a pattern, or one of its ancestors does.
    pub fn matches(&self, rel: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(patterns) => patterns.compiled.iter().any(|p| selects(p, rel)),
        }
    }

    /// Whether a dropped cache is selected: the selection matches the cache
    /// directory itself, or something inside it.
    ///
    /// The one answer to this question — [`selected_records`] and the
    /// unmatched-pattern check both ask it, differing only in `reach`.
    ///
    /// A dropped cache is not in the payload, so the entries under it are not
    /// there to be tested one by one. A pattern can select inside `dir` when its
    /// leading components can match `dir`'s and it names something below them, or
    /// (for [`Reach::ThroughGlobstar`]) it reaches a `**` first.
    fn selects_cache(&self, dir: &str, reach: Reach) -> bool {
        match self {
            Self::All => true,
            Self::Only(patterns) => {
                self.matches(dir)
                    || patterns
                        .raw
                        .iter()
                        .any(|raw| could_select_inside(normalize_pattern(raw), dir, reach))
            }
        }
    }

    /// The patterns as given; empty for [`Selection::All`].
    pub fn patterns(&self) -> &[String] {
        match self {
            Self::All => &[],
            Self::Only(patterns) => &patterns.raw,
        }
    }

    /// Whether this is a partial selection.
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Only(_))
    }

    /// The patterns, as given, that select none of `paths`.
    fn unmatched<'a>(&self, paths: impl Iterator<Item = &'a str> + Clone) -> Vec<String> {
        let Self::Only(patterns) = self else {
            return Vec::new();
        };
        patterns
            .raw
            .iter()
            .zip(&patterns.compiled)
            .filter(|(_, pattern)| !paths.clone().any(|path| selects(pattern, path)))
            .map(|(raw, _)| raw.clone())
            .collect()
    }
}

/// Whether `pattern` matches `rel` or one of its ancestors.
fn selects(pattern: &Pattern, rel: &str) -> bool {
    rel.match_indices('/')
        .map(|(at, _)| &rel[..at])
        .chain(std::iter::once(rel))
        .any(|prefix| pattern.matches_with(prefix, MATCH_OPTIONS))
}

/// How far a pattern is allowed to reach into a directory that is not in the
/// payload. See [`Selection::selects_cache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Only through components the pattern spells out: `node_modules/pkg/x`
    /// reaches into `node_modules`, `**/x` does not.
    ///
    /// What the unmatched-pattern check uses: a leading `**` must not make every
    /// dropped cache count as "known", or a mistyped `**/…` pattern would pass
    /// whenever the pack dropped any cache.
    Named,
    /// A `**` reaches anything below it, so `**/x` may select inside any cache.
    /// What the report reads: a cache that could hold a selected path is listed.
    ThroughGlobstar,
}

/// Whether `pattern`, read component by component, can select a path below
/// `dir`. See [`Selection::selects_cache`].
fn could_select_inside(pattern: &str, dir: &str, reach: Reach) -> bool {
    let mut pattern_parts = pattern.split('/');
    for dir_part in dir.split('/') {
        let Some(part) = pattern_parts.next() else {
            // The pattern ends above `dir`: it selects `dir` itself, which the
            // caller has already asked about.
            return false;
        };
        if part == "**" {
            return reach == Reach::ThroughGlobstar;
        }
        // A component that does not compile on its own (a bracket class that
        // spans a `/`) is treated as possibly matching.
        let fits = match Pattern::new(part) {
            Ok(p) => p.matches_with(dir_part, MATCH_OPTIONS),
            Err(_) => true,
        };
        if !fits {
            return false;
        }
    }
    true
}

/// A relative path as the `/`-joined string selections are matched against.
fn rel_key(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The manifest and trailer records a selection keeps.
///
/// Borrowed from the record they were selected from. Every list a partial
/// restore reports about the archive's own records comes from here, and so does
/// the attention list built from the same record — the selection is applied in
/// one function so the two cannot disagree about what was chosen.
pub(crate) struct SelectedRecords<'a> {
    /// Secrets left out of the pack whose path the selection matches.
    pub(crate) secrets: Vec<&'a SkipRecord>,
    /// Dropped caches the selection names or reaches into.
    pub(crate) caches: Vec<&'a CacheRecord>,
    /// Paths lost while packing that the selection matches. Empty unless the
    /// trailer was read.
    pub(crate) dropped: Vec<&'a DroppedRecord>,
    /// Files that changed while packing that the selection matches. Empty unless
    /// the trailer was read.
    pub(crate) changed: Vec<&'a ChangedRecord>,
}

impl SelectedRecords<'_> {
    /// Whether the selection reached none of the record's entries.
    fn is_empty(&self) -> bool {
        self.secrets.is_empty()
            && self.caches.is_empty()
            && self.dropped.is_empty()
            && self.changed.is_empty()
    }
}

/// Apply `selection` to an archive's records, as a report reads them: a cache
/// is listed when a pattern could reach into it, even through a `**`.
///
/// Under [`Selection::All`] everything the record holds comes back.
pub(crate) fn selected_records<'a>(
    record: &'a PackRecord,
    selection: &Selection,
) -> SelectedRecords<'a> {
    selected_records_reaching(record, selection, Reach::ThroughGlobstar)
}

/// [`selected_records`] with the reach into dropped caches chosen by the caller.
///
/// The one body that filters records; the two reaches differ only in what
/// [`Selection::selects_cache`] answers for a cache.
fn selected_records_reaching<'a>(
    record: &'a PackRecord,
    selection: &Selection,
    reach: Reach,
) -> SelectedRecords<'a> {
    let (dropped, changed) = match &record.trailer {
        TrailerState::Read(trailer) => (
            trailer
                .dropped_during_pack
                .iter()
                .filter(|d| selection.matches(&d.path))
                .collect(),
            trailer
                .changed_during_pack
                .iter()
                .filter(|c| selection.matches(&c.path))
                .collect(),
        ),
        _ => (Vec::new(), Vec::new()),
    };
    SelectedRecords {
        secrets: record
            .head
            .skipped_secret
            .iter()
            .filter(|s| selection.matches(&s.path))
            .collect(),
        caches: record
            .head
            .skipped_cache
            .iter()
            .filter(|c| selection.selects_cache(&c.path, reach))
            .collect(),
        dropped,
        changed,
    }
}

/// Inputs for [`restore`].
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// Archive to restore.
    pub archive: PathBuf,
    /// Directory to create and unpack into.
    pub dest: PathBuf,
    /// Unpack into `dest` even if it already exists.
    ///
    /// This overwrites, it does not wipe: entries in the pack replace their
    /// counterparts in `dest`, and files already there that the pack does not
    /// contain are left untouched. Restoring over a working copy therefore
    /// recovers everything the pack holds without deleting anything it does
    /// not know about — at the cost of leaving unrelated leftovers in place.
    pub force: bool,
    /// Predict the restore and report it, writing nothing.
    ///
    /// A restore has consequences a listing of the archive cannot show: which
    /// files in the destination would be overwritten, which would survive
    /// untouched, which symlinks would land dangling on *this* machine, and
    /// which worktree pointers would be rewritten. A dry run answers those
    /// before the first byte is written.
    ///
    /// An existing destination is not an error during a dry run — reporting
    /// what would collide is precisely the point — so `force` is not required
    /// to preview one.
    pub dry_run: bool,
    /// Which entries to restore: everything, or only what some patterns select.
    ///
    /// A partial restore writes only the selected entries and does no worktree
    /// wiring — the pointer files it would repair name absolute paths on the
    /// machine the pack came from, and writing them into a tree that holds only
    /// part of a project would break whatever worktree is already there. A
    /// pattern that matches nothing the archive knows about — no payload entry,
    /// and no secret, cache or lost path it records — is
    /// [`PackError::UnmatchedPatterns`], raised before anything is written. One
    /// that reaches only such a record is reported, not refused.
    pub selection: Selection,
}

impl RestoreOptions {
    /// Build options that restore the whole archive and refuse to touch an
    /// existing destination.
    pub fn new(archive: impl Into<PathBuf>, dest: impl Into<PathBuf>) -> Self {
        Self {
            archive: archive.into(),
            dest: dest.into(),
            force: false,
            dry_run: false,
            selection: Selection::All,
        }
    }
}

/// What [`restore`] did — or, on a dry run, what it would do.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    /// Where the project was restored, or would be.
    pub dest: PathBuf,
    /// Manifest read from the archive.
    pub manifest: Manifest,
    /// Whether this was a prediction rather than a restore.
    pub dry_run: bool,
    /// Number of entries written, or that would be written.
    pub entries_written: u64,
    /// Whether the destination already exists.
    ///
    /// Only meaningful on a dry run; a real restore either refused or was
    /// given `force`.
    pub destination_exists: bool,
    /// Existing files the restore would replace.
    ///
    /// Populated on a dry run only. Empty when the destination is new.
    pub would_overwrite: Vec<String>,
    /// Existing files the pack does not carry, which would survive the restore.
    ///
    /// This is the concrete form of "`--force` overwrites, it does not wipe":
    /// everything listed here is still there afterwards. Populated on a dry
    /// run only.
    pub would_remain: Vec<String>,
    /// Worktrees whose pointer files were rewritten for the new location.
    ///
    /// Includes worktrees that live *beside* the root rather than inside it:
    /// their contents travel in their own pack, but the wiring is repaired here
    /// as soon as both halves are on this machine.
    pub rewritten_worktrees: Vec<String>,
    /// Worktrees registered at pack time whose checkout is not on this machine.
    ///
    /// Their contents are not in this pack — restore the pack that holds them
    /// and the wiring completes itself, in either order.
    pub missing_worktrees: Vec<String>,
    /// Worktree pairings left unwired because the counterpart's place is
    /// occupied by something that is not this worktree's other half.
    ///
    /// Nothing was written: wiring writes both pointer files, and one of them
    /// belongs to whatever is sitting there — an unrelated repository, or a
    /// worktree of a different one. Overwriting it would break that project to
    /// repair this one, so the collision is reported and the decision is the
    /// operator's.
    pub conflicting_worktrees: Vec<WorktreeConflict>,
    /// Set when this pack is a worktree checkout and its repository was not
    /// found beside the restored root, leaving the checkout with no repository.
    ///
    /// Holds the repository's path as of pack time, as a hint for where its
    /// pack belongs.
    pub missing_worktree_parent: Option<String>,
    /// Restored symlinks whose targets do not exist on this machine.
    ///
    /// Covers every link the pack reported. Links the pack's author declared
    /// under `no_link_report` are restored but never checked here, which is
    /// what [`Self::link_reports_suppressed`] exists to say.
    pub dangling_symlinks: Vec<SymlinkRecord>,
    /// `no_link_report` rules that were in force when this pack was written.
    ///
    /// Informational, and deliberately not part of [`Self::needs_attention`]:
    /// the author declared those links expected, so there is nothing to act on.
    /// It is reported anyway because otherwise an empty `dangling_symlinks`
    /// reads as "every link here is fine" when it means "every link I was
    /// allowed to look at is fine".
    pub link_reports_suppressed: Vec<String>,
    /// Cache directories the pack deliberately dropped; regenerate as needed.
    ///
    /// Each carries the file count and size that went with it, so a directory
    /// that was named a cache by mistake is visible as one whose figures do not
    /// look like a build tree's.
    pub regenerable_caches: Vec<CacheRecord>,
    /// Secrets the pack deliberately did not carry; move them out of band.
    pub secrets_not_carried: Vec<SkipRecord>,
    /// Hard links the archive carried, which this restore did not create.
    ///
    /// Each carries the command that would create it. Deciding whether to run
    /// it is the operator's, which is the whole reason the entry is listed
    /// here rather than acted on — see [`HardLinkRecord`].
    pub hard_links_not_created: Vec<HardLinkRecord>,
    /// The patterns this restore was limited to; empty means the whole archive.
    ///
    /// This is how a caller tells a partial restore from a full one: the
    /// worktree fields above are empty after both a partial restore (which wires
    /// nothing) and a full one of a pack with no worktrees.
    pub selection_patterns: Vec<String>,
    /// Worktree pointer files the selection matched and this restore did not
    /// write, relative to the restored root.
    ///
    /// Only a partial restore leaves any: a pointer names absolute paths on the
    /// machine the pack came from, and it is repaired only by wiring both halves
    /// of a worktree together, which a partial restore does not do.
    pub pointers_not_restored: Vec<String>,
    /// Everything above that needs the operator, as one list, plus what the
    /// archive's trailer says was lost while it was being packed.
    ///
    /// This is the single answer to "does this restore need a look?": the lists
    /// above stay for callers that want the detail, and [`Self::needs_attention`]
    /// and [`Self::outcome`] are both read off it. `link_reports_suppressed` and
    /// `regenerable_caches` are informational and contribute nothing, as they
    /// never did.
    pub attention: Vec<Attention>,
}

/// A hard link the archive carried and the restore did not create.
///
/// A hard link is a second name for a file that already exists, and the archive
/// says which one. That target is not carried in the pack and not checked
/// against it — it names something on the machine the restore is landing on. A
/// crafted archive can therefore name any file the operator can read, and
/// creating the link would publish that file's contents into the restored tree
/// under a name of the archive's choosing.
///
/// Nothing this crate writes produces one: the scan stores every file as its
/// own regular entry, so two names for one inode come back as two files. A hard
/// link entry is thus always from another producer, and there is no reading of
/// it that makes creating it automatically the right thing to do.
///
/// It is also not passed over in silence. Skipping quietly would leave the
/// restored tree missing a path the archive listed, with nothing to say why.
/// The record names the link, the target as the archive wrote it, and a command
/// that creates it — to be run once the operator has looked at what the target
/// actually is.
#[derive(Debug, Clone, Serialize)]
pub struct HardLinkRecord {
    /// Path of the link, relative to the restored root.
    pub path: String,
    /// The file the archive says the link should point at, exactly as written.
    ///
    /// Two shapes occur. A target inside the payload is a link to another file
    /// in this same pack, which is what a tar writer produces for a project
    /// that contains hard links; it reads as an archive-relative path like
    /// `payload/b.txt`. Anything else names a file on the machine doing the
    /// restore, and is absolute and pointing anywhere if the archive says so.
    pub target: String,
    /// A POSIX `ln` invocation that would create the link, both paths quoted.
    ///
    /// A target inside the payload is resolved to where that entry actually
    /// landed, so the command works from any directory. One outside it is used
    /// as written, because that is the only thing it can mean.
    pub command: String,
}

impl HardLinkRecord {
    /// Describe one hard link entry against the destination it would land in.
    fn new(dest: &Path, rel: &Path, target: &str) -> Self {
        let at = dest.join(rel);
        Self {
            path: rel.display().to_string(),
            target: target.to_string(),
            command: format!(
                "ln {} {}",
                shell_quote(&resolve_link_target(dest, target)),
                shell_quote(&at.display().to_string())
            ),
        }
    }
}

/// Where a hard link's target actually is, once the restore has run.
///
/// A target naming another payload entry is archive-relative, so quoting it
/// into a command would aim it at whatever the operator's working directory
/// happens to hold. It is resolved against the destination instead. A target
/// that is not in the payload, or one that would leave the destination, is
/// returned as written: it refers to something outside this pack, and rewriting
/// it would be inventing a claim the archive did not make.
fn resolve_link_target(dest: &Path, target: &str) -> String {
    Path::new(target)
        .strip_prefix(PAYLOAD_PREFIX)
        .ok()
        .and_then(|rel| Contained::entry(rel).ok())
        .map_or_else(
            || target.to_string(),
            |rel| rel.join_onto(dest).display().to_string(),
        )
}

/// Wrap a path for a POSIX shell, so a name with a space or a quote in it
/// survives being pasted into one.
fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}

/// A worktree pairing that was found occupied by something other than this
/// worktree's counterpart.
///
/// Wiring is a write to both halves, and one of the two files belongs to
/// whatever sits at the counterpart's place. When that occupant cannot be
/// confirmed as this worktree's other half — its pointer names a different
/// repository, or it is an independent repository outright — nothing is
/// written and the collision is reported instead.
#[derive(Debug, Clone, Serialize)]
pub struct WorktreeConflict {
    /// Worktree name under `.git/worktrees/`.
    pub name: String,
    /// The occupied path the wiring stopped at.
    pub path: String,
    /// What was found there.
    pub found: String,
}

impl RestoreReport {
    /// Whether anything needs operator attention after the restore.
    ///
    /// On a dry run this reads as "would need attention", and additionally
    /// counts a destination that already holds files: proceeding there needs
    /// `--force`, and whatever the pack does not carry stays behind.
    pub fn needs_attention(&self) -> bool {
        self.outcome().needs_attention()
    }

    /// How the restore ended: [`Outcome::Attention`] when [`Self::attention`] has
    /// anything in it, else [`Outcome::Success`]. A restore that failed returned
    /// an error and has no report.
    pub fn outcome(&self) -> Outcome {
        Outcome::from_attention(&self.attention)
    }

    /// Fill [`Self::attention`] from the lists already on the report and the
    /// archive's record.
    ///
    /// The archive's own items come from [`attention::of_record`]; the rest are
    /// this restore's findings on this machine, one item per entry of the list
    /// that holds it, so the two cannot disagree.
    ///
    /// The two lists that restate the archive's own record — `secrets_not_carried`
    /// and `regenerable_caches` — are filled here, from [`selected_records`], the
    /// function `of_record` selects with too.
    fn with_attention(mut self, trailer: TrailerState, selection: &Selection) -> Self {
        let record = PackRecord {
            head: self.manifest.clone(),
            trailer,
        };
        let selected = selected_records(&record, selection);
        self.secrets_not_carried = selected.secrets.into_iter().cloned().collect();
        self.regenerable_caches = selected.caches.into_iter().cloned().collect();
        let mut items = attention::of_record(&record, Operation::Restore(selection));
        items.extend(
            self.dangling_symlinks
                .iter()
                .map(|s| Attention::DanglingSymlink {
                    path: s.path.clone(),
                    target: s.target.clone(),
                }),
        );
        items.extend(
            self.missing_worktrees
                .iter()
                .map(|name| Attention::MissingWorktree { name: name.clone() }),
        );
        items.extend(
            self.conflicting_worktrees
                .iter()
                .map(|c| Attention::ConflictingWorktree {
                    name: c.name.clone(),
                    path: c.path.clone(),
                    found: c.found.clone(),
                }),
        );
        if let Some(parent_root) = &self.missing_worktree_parent {
            items.push(Attention::MissingWorktreeParent {
                parent_root: parent_root.clone(),
            });
        }
        items.extend(
            self.would_overwrite
                .iter()
                .map(|path| Attention::WouldOverwrite { path: path.clone() }),
        );
        items.extend(
            self.would_remain
                .iter()
                .map(|path| Attention::WouldRemain { path: path.clone() }),
        );
        items.extend(
            self.hard_links_not_created
                .iter()
                .map(|h| Attention::HardLinkNotCreated {
                    path: h.path.clone(),
                    target: h.target.clone(),
                    command: h.command.clone(),
                }),
        );
        items.extend(
            self.pointers_not_restored
                .iter()
                .map(|path| Attention::PointerNotRestored { path: path.clone() }),
        );
        self.attention = items;
        self
    }
}

/// Restore a pack.
///
/// # Arguments
///
/// * `opts` — Archive path, destination, and whether to reuse an existing
///   destination directory.
///
/// # Returns
///
/// A [`RestoreReport`] describing the repairs made and the follow-up the
/// operator still owns.
///
/// # Errors
///
/// - [`PackError::DestinationExists`] if `dest` exists and `force` is unset.
/// - [`PackError::UnsupportedFormat`] if the pack is newer than this build.
/// - [`PackError::EscapingArchivePath`], [`PackError::EscapingManifestPath`],
///   [`PackError::WriteThroughSymlink`] or [`PackError::UnusableArchiveEntry`]
///   if the archive is crafted. The manifest is checked before the first byte
///   is written, so an archive that lies about where its worktrees go is
///   refused with the destination still empty.
/// - [`PackError::UnmatchedPatterns`] if a partial selection has a pattern that
///   matches nothing the archive knows about (no payload entry, and no secret,
///   cache or lost path it records). Raised before the destination is created,
///   so nothing is written.
/// - [`PackError::Io`] on read or write failure.
pub fn restore(opts: &RestoreOptions) -> Result<RestoreReport, PackError> {
    let manifest = crate::inspect::verify(&opts.archive)?;
    let checked = check_archive_paths(&manifest)?;
    let destination_exists = opts.dest.exists();
    let withheld = withheld_pointers(&opts.selection, &checked);

    if opts.dry_run {
        let chosen = choose(&opts.archive, &manifest, &opts.selection, &withheld)?;
        return predict(opts, &checked, &manifest, destination_exists, chosen);
    }

    if destination_exists && !opts.force {
        return Err(PackError::DestinationExists(opts.dest.clone()));
    }
    // A partial restore reads the payload list first, so a pattern that matches
    // nothing is refused before the destination exists, and so the set it writes
    // is the one a dry run predicts. A whole restore has nothing to check and
    // reads the archive once, as it always did.
    let chosen = if opts.selection.is_partial() {
        choose(&opts.archive, &manifest, &opts.selection, &withheld)?
    } else {
        Chosen::whole()
    };
    std::fs::create_dir_all(&opts.dest)?;
    let dest = resolve_dest(&opts.dest);

    let (entries_written, hard_links_not_created, trailer) =
        unpack_payload(&opts.archive, &dest, &chosen)?;
    // Wiring writes both pointer files of a worktree, and a partial restore has
    // only some of the tree: it wires nothing.
    let plan = if opts.selection.is_partial() {
        WorktreePlan::default()
    } else {
        plan_worktree_pointers(&dest, &checked, &manifest, true)
    };
    let rewritten_worktrees = apply_worktree_plan(&plan)?;

    let dangling_symlinks = chosen
        .symlinks(&manifest)
        .filter(|s| is_dangling(&dest, s))
        .cloned()
        .collect();

    let link_reports_suppressed = manifest.no_link_report_applied.clone();

    Ok(RestoreReport {
        dest,
        dry_run: false,
        entries_written,
        destination_exists,
        would_overwrite: Vec::new(),
        would_remain: Vec::new(),
        rewritten_worktrees,
        missing_worktrees: plan.missing,
        conflicting_worktrees: plan.conflicted,
        missing_worktree_parent: plan.missing_parent,
        dangling_symlinks,
        link_reports_suppressed,
        // Filled by `with_attention`, from the same selection as the items.
        regenerable_caches: Vec::new(),
        secrets_not_carried: Vec::new(),
        hard_links_not_created,
        selection_patterns: opts.selection.patterns().to_vec(),
        pointers_not_restored: chosen.pointers_not_restored,
        manifest,
        attention: Vec::new(),
    }
    .with_attention(trailer, &opts.selection))
}

/// The set of payload entries a restore takes, decided once.
///
/// [`choose`] builds it; the dry run reports from it and [`unpack_payload`]
/// writes exactly it, so the prediction and the restore cannot select by two
/// routes. The same set answers which recorded symlinks and hard links belong to
/// the restore. A whole restore does not scan ahead, so it carries
/// [`Chosen::whole`], which says "everything" without listing it.
struct Chosen {
    /// Every entry is taken, as under [`Selection::All`]; the sets below are then
    /// not consulted for membership.
    everything: bool,
    /// Payload paths the restore writes, in archive order.
    paths: Vec<String>,
    /// `paths`, for lookup.
    written: BTreeSet<String>,
    /// Hard links the restore reports, as `(path, target)`.
    hard_links: Vec<(String, String)>,
    /// `hard_links`' paths, for lookup.
    linked: BTreeSet<String>,
    /// Selected worktree pointer files the restore leaves unwritten.
    pointers_not_restored: Vec<String>,
    /// What the pass saw of the trailer.
    trailer: TrailerState,
}

impl Chosen {
    /// Everything, without having read the payload list.
    fn whole() -> Self {
        Self {
            everything: true,
            paths: Vec::new(),
            written: BTreeSet::new(),
            hard_links: Vec::new(),
            linked: BTreeSet::new(),
            pointers_not_restored: Vec::new(),
            trailer: TrailerState::Absent,
        }
    }

    /// Whether the payload entry at `rel` is written.
    fn writes(&self, rel: &str) -> bool {
        self.everything || self.written.contains(rel)
    }

    /// Whether the hard link at `rel` is one this restore reports.
    fn reports_hard_link(&self, rel: &str) -> bool {
        self.everything || self.linked.contains(rel)
    }

    /// The manifest's recorded symlinks that belong to this restore.
    fn symlinks<'a>(
        &'a self,
        manifest: &'a Manifest,
    ) -> impl Iterator<Item = &'a SymlinkRecord> + 'a {
        manifest
            .symlinks
            .iter()
            .filter(move |s| self.everything || self.written.contains(&s.path))
    }
}

/// Read the payload list and take the selected part of it.
///
/// This is the pass a dry run always made; a partial real restore makes it too,
/// before it writes, so that both ask the same question of the same list.
///
/// # Errors
///
/// - [`PackError::UnmatchedPatterns`] if a pattern selects nothing the archive
///   knows about: no payload path, and nothing it records as a secret it did not
///   carry, a cache it dropped, or a path that changed or was lost while packing.
///   A pattern that reaches only such a record is not an error — the archive says
///   the path was deliberately not carried, and the restore reports that through
///   the usual lists and attention items instead of claiming the path is absent.
/// - As [`crate::inspect::scan_payload`].
fn choose(
    archive: &Path,
    manifest: &Manifest,
    selection: &Selection,
    withheld: &BTreeSet<String>,
) -> Result<Chosen, PackError> {
    let payload = crate::inspect::scan_payload(archive)?;
    let Payload {
        paths,
        hard_links,
        trailer,
    } = payload;

    let unmatched = selection.unmatched(
        paths
            .iter()
            .map(String::as_str)
            .chain(hard_links.iter().map(|(rel, _)| rel.as_str())),
    );
    if !unmatched.is_empty() {
        // Each pattern left over is asked of the same filter the report uses,
        // alone, so "the archive knows about it" and "the report lists it" are
        // one answer.
        let record = PackRecord {
            head: manifest.clone(),
            trailer: trailer.clone(),
        };
        // A cache counts only when the pattern names it or reaches into it by
        // its own components, not through a leading `**` ([`Reach::Named`]).
        let nowhere: Vec<String> = unmatched
            .into_iter()
            .filter(|raw| {
                Selection::only(std::slice::from_ref(raw)).map_or(true, |alone| {
                    selected_records_reaching(&record, &alone, Reach::Named).is_empty()
                })
            })
            .collect();
        if !nowhere.is_empty() {
            return Err(PackError::UnmatchedPatterns { patterns: nowhere });
        }
    }

    // The one place the selection picks payload entries. Everything after this
    // — the prediction, the writer, the symlink and hard link lists — reads the
    // set built here.
    let mut chosen = Chosen {
        everything: !selection.is_partial(),
        paths: Vec::new(),
        written: BTreeSet::new(),
        hard_links: hard_links
            .into_iter()
            .filter(|(rel, _)| selection.matches(rel))
            .collect(),
        linked: BTreeSet::new(),
        pointers_not_restored: Vec::new(),
        trailer,
    };
    chosen.linked = chosen
        .hard_links
        .iter()
        .map(|(rel, _)| rel.clone())
        .collect();
    for path in paths.into_iter().filter(|p| selection.matches(p)) {
        if withheld.contains(&path) {
            chosen.pointers_not_restored.push(path);
        } else {
            chosen.written.insert(path.clone());
            chosen.paths.push(path);
        }
    }
    Ok(chosen)
}

/// The worktree pointer files a partial restore must not write.
///
/// Each names absolute paths on the machine the pack came from. A whole restore
/// rewrites them for the new location as it wires a worktree's two halves
/// together; a partial one does no wiring, so a pointer it extracted would be
/// left aimed at the old machine — or, over an existing tree, would replace a
/// working pointer with one that is wrong. The set is empty for
/// [`Selection::All`], which writes them and then repairs them.
///
/// Three kinds: a registered worktree's admin `gitdir`, an included worktree's
/// own `.git` file, and the root's `.git` file when the root is itself a
/// worktree.
fn withheld_pointers(selection: &Selection, checked: &Checked<'_>) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    if !selection.is_partial() {
        return files;
    }
    for worktree in &checked.worktrees {
        files.insert(format!(
            ".git/worktrees/{}/gitdir",
            rel_key(worktree.name.as_path())
        ));
        if let Some(path) = &worktree.path {
            files.insert(format!("{}/.git", rel_key(path.as_path())));
        }
    }
    if checked.origin.is_some() {
        files.insert(".git".to_string());
    }
    files
}

/// Work out what a restore would do, touching nothing.
///
/// Everything here is derived from the archive plus the current state of the
/// destination, so the prediction is about *this* machine — a symlink is
/// reported as dangling because its target is absent here, not because it was
/// absent where the pack was made.
///
/// The archive's paths were checked by the caller, before this and before a
/// real restore alike, so a dry run refuses exactly the archives a restore
/// would refuse rather than describing an operation that would abort.
fn predict(
    opts: &RestoreOptions,
    checked: &Checked<'_>,
    manifest: &Manifest,
    destination_exists: bool,
    chosen: Chosen,
) -> Result<RestoreReport, PackError> {
    let dest = resolve_dest(&opts.dest);
    let partial = opts.selection.is_partial();
    // What will exist once the restore has run: the chosen entries only.
    let payload_set: BTreeSet<&str> = chosen.paths.iter().map(|s| s.as_str()).collect();
    let hard_links_not_created = chosen
        .hard_links
        .iter()
        .map(|(rel, target)| HardLinkRecord::new(&dest, Path::new(rel), target))
        .collect();

    let (would_overwrite, would_remain) = if destination_exists {
        let (overwrite, remain) = compare_destination(&dest, &payload_set);
        // "Remains" is the rest of a tree the pack was meant to replace as a
        // whole; a partial restore replaces none of it, so every other file
        // staying is the point and not a finding.
        (overwrite, if partial { Vec::new() } else { remain })
    } else {
        (Vec::new(), Vec::new())
    };

    let plan = if partial {
        WorktreePlan::default()
    } else {
        plan_worktree_pointers(&dest, checked, manifest, false)
    };
    let rewritten_worktrees = plan.pairs.iter().map(|p| p.name.clone()).collect();

    let dangling_symlinks = chosen
        .symlinks(manifest)
        .filter(|s| would_dangle(&dest, s, &payload_set))
        .cloned()
        .collect();

    let link_reports_suppressed = manifest.no_link_report_applied.clone();

    Ok(RestoreReport {
        dest,
        dry_run: true,
        entries_written: chosen.paths.len() as u64,
        destination_exists,
        would_overwrite,
        would_remain,
        rewritten_worktrees,
        missing_worktrees: plan.missing,
        conflicting_worktrees: plan.conflicted,
        missing_worktree_parent: plan.missing_parent,
        dangling_symlinks,
        link_reports_suppressed,
        // Filled by `with_attention`, from the same selection as the items.
        regenerable_caches: Vec::new(),
        secrets_not_carried: Vec::new(),
        hard_links_not_created,
        selection_patterns: opts.selection.patterns().to_vec(),
        pointers_not_restored: chosen.pointers_not_restored,
        manifest: manifest.clone(),
        attention: Vec::new(),
    }
    .with_attention(chosen.trailer, &opts.selection))
}

/// Settle on the destination path, whether or not it exists yet.
///
/// A restore creates the directory and then canonicalizes it, which resolves
/// every symlink on the way and makes the path absolute. A dry run must not
/// create anything, so it used to canonicalize a directory that was not there,
/// fail, and keep the path as the caller typed it. The two then answered
/// different questions: a relative destination, or one under a symlinked
/// parent, put the prediction's idea of "beside the root" somewhere the restore
/// would never look, and the worktree wiring it forecast was not the wiring that
/// would happen.
///
/// So resolve as far as the filesystem allows and no further: canonicalize the
/// nearest ancestor that exists, then re-attach the part that does not. Those
/// missing components can only become real directories, never symlinks, so this
/// is the same path a restore arrives at after creating them — reached without
/// creating anything.
fn resolve_dest(dest: &Path) -> PathBuf {
    let absolute = std::path::absolute(dest).unwrap_or_else(|_| dest.to_path_buf());

    let mut missing = Vec::new();
    let mut cursor = absolute.as_path();
    loop {
        if let Ok(existing) = std::fs::canonicalize(cursor) {
            let mut resolved = existing;
            resolved.extend(missing.iter().rev());
            return resolved;
        }
        // Nothing exists all the way up, or the path ran out of names to
        // strip: the lexically absolute form is the best answer available.
        let (Some(parent), Some(name)) = (cursor.parent(), cursor.file_name()) else {
            return absolute;
        };
        missing.push(name.to_os_string());
        cursor = parent;
    }
}

/// Split the destination's existing files into "would be replaced" and
/// "would survive".
///
/// Directories are ignored on both sides: only file contents can be lost, and
/// a directory that exists in both places is not a collision worth reporting.
fn compare_destination(dest: &Path, incoming: &BTreeSet<&str>) -> (Vec<String>, Vec<String>) {
    let mut overwrite = Vec::new();
    let mut remain = Vec::new();

    let walker = walkdir::WalkDir::new(dest)
        .follow_links(false)
        .min_depth(1)
        .sort_by_file_name();

    for entry in walker.into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_dir() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(dest) else {
            continue;
        };
        let rel = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if rel.is_empty() {
            continue;
        }
        if incoming.contains(rel.as_str()) {
            overwrite.push(rel);
        } else {
            remain.push(rel);
        }
    }

    (overwrite, remain)
}

/// Whether a symlink from the archive would land dangling here.
///
/// The link does not exist yet, so its target is resolved as it *would* be.
/// An absolute target is checked as written — it keeps pointing at the machine
/// it named, which is exactly why moving a project can break it. A relative
/// target is resolved inside the restored tree, and may well be satisfied by
/// the pack itself: the target file does not exist on disk yet, but it is in
/// the payload and will be there by the time the link is. Checking the
/// filesystem alone would report every such link as dangling.
fn would_dangle(dest: &Path, record: &SymlinkRecord, payload: &BTreeSet<&str>) -> bool {
    let target = Path::new(&record.target);

    if target.is_absolute() {
        return !target.exists();
    }

    let link_parent = Path::new(&record.path).parent().unwrap_or(Path::new(""));
    let resolved = crate::scan::normalize(&link_parent.join(target));

    let as_key = resolved
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if payload.contains(as_key.as_str()) {
        // The pack supplies it; it will exist alongside the link.
        return false;
    }

    !dest.join(&resolved).exists()
}

/// What a restore does with an archive entry, decided by its type alone.
///
/// This crate's writer emits three shapes — directories, regular files,
/// symlinks — so every other type in `tar::EntryType` came from another
/// producer. Naming the decision as an enum puts it in one exhaustive match:
/// the type is `#[non_exhaustive]`, and tar's own default for a type it does
/// not recognize is to write it out as a regular file, which turns "I do not
/// know what this is" into a write. Here an unrecognized type has to be given
/// a case before it can reach the filesystem.
pub(crate) enum EntryPlan {
    /// Written out as it stands.
    Extract,
    /// Reported and not created — see [`HardLinkRecord`].
    HardLink,
    /// Refused, carrying the words the error and the report use for it.
    Refuse(&'static str),
}

/// Classify one archive entry.
pub(crate) fn entry_plan(kind: tar::EntryType) -> EntryPlan {
    use tar::EntryType as T;

    match kind {
        // `Continuous` is a high-performance variant of a regular file, and
        // every reader treats it as one.
        T::Regular | T::Continuous | T::Directory | T::Symlink => EntryPlan::Extract,
        T::Link => EntryPlan::HardLink,
        T::Char => EntryPlan::Refuse("character device"),
        T::Block => EntryPlan::Refuse("block device"),
        T::Fifo => EntryPlan::Refuse("named pipe"),
        T::GNUSparse => EntryPlan::Refuse("sparse file"),
        // tar folds these into the entry they describe and never yields one on
        // its own, so reaching here means a malformed header.
        T::GNULongName | T::GNULongLink | T::XHeader | T::XGlobalHeader => {
            EntryPlan::Refuse("stray extension header")
        }
        _ => EntryPlan::Refuse("entry of an unrecognized type"),
    }
}

/// Extract the selected `payload/` entries into `dest`, stripping the prefix.
///
/// Every entry is checked, chosen or not — an archive that carries an escaping
/// name or a type a pack never contains is refused whatever was asked for. Only
/// then is an entry written, and only when `chosen` says so: the writer looks
/// each entry up in the set [`choose`] built and does not select again.
///
/// Returns the number of entries written, the hard links that were not, and what
/// the pass saw of the trailer — it is the last entry, so extracting is the one
/// moment the restore passes over it for free.
fn unpack_payload(
    archive: &Path,
    dest: &Path,
    chosen: &Chosen,
) -> Result<(u64, Vec<HardLinkRecord>, TrailerState), PackError> {
    let file = File::open(archive)?;
    let decoder = zstd::stream::Decoder::new(file)?;
    let mut tar = tar::Archive::new(decoder);

    // Directories confirmed to be real (not symlinks), so each ancestor is
    // checked once rather than once per entry underneath it.
    let mut real_dirs: HashSet<PathBuf> = HashSet::new();

    let mut written = 0u64;
    let mut hard_links = Vec::new();
    let mut trailer: Option<TrailerState> = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        if path.as_os_str() == TRAILER_NAME {
            // The first one is the one that counts; verification judges
            // anything that follows it.
            if trailer.is_none() {
                trailer = Some(read_trailer_state(&mut entry));
            }
            continue;
        }
        let Ok(rel) = path.strip_prefix(PAYLOAD_PREFIX) else {
            // The manifest entry, and anything else outside the payload.
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        // Refuse anything that would escape the destination, and stop: a pack
        // is normally produced by this same crate, but an archive is an
        // untrusted input the moment it arrives from elsewhere, and one that
        // carries such an entry is not trustworthy in what remains either.
        let rel = Contained::entry(rel)?;
        let key = rel_key(rel.as_path());

        match entry_plan(entry.header().entry_type()) {
            EntryPlan::Extract => {
                if !chosen.writes(&key) {
                    continue;
                }
            }
            EntryPlan::HardLink => {
                // The target names a file on *this* machine, not one the pack
                // carries, so there is nothing to check it against and no
                // reading of it that makes linking automatically right.
                let target = entry.link_name()?.map(|t| t.display().to_string());
                let Some(target) = target.filter(|t| !t.is_empty()) else {
                    return Err(PackError::UnusableArchiveEntry {
                        path: rel.as_path().display().to_string(),
                        kind: "hard link naming no target".to_string(),
                    });
                };
                if chosen.reports_hard_link(&key) {
                    hard_links.push(HardLinkRecord::new(dest, rel.as_path(), &target));
                }
                continue;
            }
            EntryPlan::Refuse(kind) => {
                return Err(PackError::UnusableArchiveEntry {
                    path: rel.as_path().display().to_string(),
                    kind: kind.to_string(),
                });
            }
        }

        // The same escape, routed indirectly: an earlier entry plants a
        // symlink and a later one names a path through it, which would land
        // the write wherever the link points. Legitimate packs cannot produce
        // this shape — the scan never descends into a symlinked directory —
        // so it too refuses the archive.
        ensure_real_ancestors(dest, rel.as_path(), &mut real_dirs)?;

        let out = rel.join_onto(dest);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Re-extracting over an existing link fails on some platforms; clear it.
        if out.is_symlink() {
            std::fs::remove_file(&out)?;
        }
        entry.unpack(&out)?;
        written += 1;
    }

    Ok((written, hard_links, trailer.unwrap_or(TrailerState::Absent)))
}

/// Refuse an entry whose ancestors include a symlink.
///
/// Writing `a/b/x` when `a/b` is a link puts `x` wherever the link points —
/// outside the destination, if the archive planted the link there first. Every
/// existing ancestor must therefore be a real directory before the entry is
/// written; a missing one is fine, since `create_dir_all` will create it as a
/// real directory.
///
/// Only ancestors confirmed to exist as non-links are cached: a path that did
/// not exist at check time may be a symlink planted by a later entry, so it is
/// re-examined when next seen.
///
/// # Errors
///
/// [`PackError::WriteThroughSymlink`] naming the entry and the link.
fn ensure_real_ancestors(
    dest: &Path,
    rel: &Path,
    real_dirs: &mut HashSet<PathBuf>,
) -> Result<(), PackError> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    let mut cur = dest.to_path_buf();
    for component in parent.components() {
        cur.push(component);
        if real_dirs.contains(&cur) {
            continue;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PackError::WriteThroughSymlink {
                    path: rel.display().to_string(),
                    via: cur,
                });
            }
            Ok(_) => {
                real_dirs.insert(cur.clone());
            }
            // Not there yet; created as a real directory just below.
            Err(_) => {}
        }
    }
    Ok(())
}

/// One worktree's wiring, named on both sides.
///
/// The two paths are always written as a pair: writing one without the other
/// leaves the worktree half-attached, which git reports as a broken worktree
/// rather than as no worktree at all.
#[derive(Debug, Clone)]
struct PointerPair {
    /// Worktree name under `.git/worktrees/`.
    name: String,
    /// The repository's admin directory for this worktree.
    admin: PathBuf,
    /// The worktree checkout's own `.git` file.
    dot_git: PathBuf,
}

/// What the restore intends to do about worktree wiring.
#[derive(Debug, Default)]
struct WorktreePlan {
    /// Pairs that can be wired up, in report order.
    pairs: Vec<PointerPair>,
    /// Registered worktrees whose checkout could not be found here.
    missing: Vec<String>,
    /// Pairings stopped because the counterpart's place is occupied by
    /// something that is not this worktree's other half.
    conflicted: Vec<WorktreeConflict>,
    /// Set when this pack is a worktree whose repository is not here.
    missing_parent: Option<String>,
}

/// The archive's claims about where things go, checked before any of them is
/// joined onto the destination.
///
/// Built once, at the top of both a restore and a dry run, so the two cannot
/// disagree about which archives are acceptable — and built *before* the first
/// byte is written, so an archive that lies is refused with the destination
/// still untouched.
struct Checked<'a> {
    /// Registered worktrees, names and locations checked.
    worktrees: Vec<CheckedWorktree<'a>>,
    /// The repository this pack belongs to, when the pack is a worktree.
    origin: Option<CheckedOrigin<'a>>,
}

/// A registered worktree whose archive-supplied paths have been checked.
struct CheckedWorktree<'a> {
    /// Directory name under `.git/worktrees/`.
    name: Contained,
    /// Location under the root, when the checkout travels in this pack.
    ///
    /// `None` means the checkout is elsewhere on the machine; nothing is joined
    /// onto the destination for it, and it is looked for beside the new root
    /// instead.
    path: Option<Contained>,
    /// The record as written, for the fields that are not destination paths.
    record: &'a WorktreeRecord,
}

/// The repository a packed worktree belongs to, its name checked.
struct CheckedOrigin<'a> {
    /// This worktree's name under the repository's `.git/worktrees/`.
    name: Contained,
    /// The record as written.
    origin: &'a WorktreeOrigin,
}

/// Check every path the archive supplies for a place under the destination.
///
/// The payload's entry names were always checked; the manifest's were not, and
/// they are the same kind of claim — `dest.join(record.path)` writes wherever
/// `record.path` says, and `Path::join` hands the whole result to an absolute
/// one. Checking them here rather than at each use is what makes the check
/// impossible to skip: the wiring code below is handed `Contained` values and
/// has no access to the raw strings.
///
/// # Errors
///
/// [`PackError::EscapingManifestPath`] naming the field that carried the path.
fn check_archive_paths(manifest: &Manifest) -> Result<Checked<'_>, PackError> {
    let mut worktrees = Vec::with_capacity(manifest.worktrees.len());
    for record in &manifest.worktrees {
        worktrees.push(CheckedWorktree {
            name: Contained::name("worktrees[].name", &record.name)?,
            path: record
                .path
                .as_deref()
                .map(|raw| Contained::path("worktrees[].path", raw))
                .transpose()?,
            record,
        });
    }

    let origin = match &manifest.worktree_of {
        Some(origin) => Some(CheckedOrigin {
            name: Contained::name("worktree_of.name", &origin.name)?,
            origin,
        }),
        None => None,
    };

    // Symlink paths are joined onto the destination too — the report asks of
    // each one whether it landed dangling, which is a question about a path
    // inside the restored tree and nowhere else.
    for link in &manifest.symlinks {
        Contained::path("symlinks[].path", &link.path)?;
    }

    Ok(Checked { worktrees, origin })
}

/// What the wiring decision came to for one worktree.
///
/// The three layouts used to be three inline branches, and the one that
/// believed both halves were already inside the destination wrote without
/// checking anything — an assumption nothing enforced, since the location came
/// from the manifest. Naming the outcomes makes every branch answer the same
/// question and makes both callers match exhaustively, so a layout added later
/// cannot reach [`apply_worktree_plan`] without a case being written for it.
enum Wiring {
    /// Both pointer files may be written.
    Wire(PointerPair),
    /// The counterpart's place holds something that is not this worktree's
    /// other half. Nothing is written.
    Occupied(WorktreeConflict),
    /// The counterpart is not on this machine.
    Absent,
    /// Nothing to repair here.
    Nothing,
}

/// Decide what worktree wiring this restore can repair, writing nothing.
///
/// Three layouts occur, and all three are decided from the manifest plus what
/// is on disk *outside* the destination — never from the payload, which is why
/// a dry run can answer the same question as the real restore:
///
/// 1. **worktree inside the root** (`.worktrees/<name>`). Both halves travel in
///    this one pack, so the pair is always wireable.
/// 2. **worktree beside the root** — what `git worktree add ../<name>` makes.
///    The halves live in two packs, so this one can only be wired once the
///    other has been restored. The counterpart is looked for at the same offset
///    from the new root that it had from the old one, which is where restoring
///    a set of sibling projects puts it.
/// 3. **the root is itself a worktree**, and its repository is the counterpart.
///    Same lookup, mirrored.
///
/// Cases 2 and 3 make the operation order-independent: whichever pack is
/// restored second finds the first and completes the wiring, and re-restoring
/// with `force` repairs a pair that was incomplete at the time.
fn plan_worktree_pointers(
    dest: &Path,
    checked: &Checked<'_>,
    manifest: &Manifest,
    unpacked: bool,
) -> WorktreePlan {
    let mut plan = WorktreePlan::default();

    for worktree in &checked.worktrees {
        match decide_worktree(dest, worktree, manifest, unpacked) {
            Wiring::Wire(pair) => plan.pairs.push(pair),
            Wiring::Occupied(conflict) => plan.conflicted.push(conflict),
            Wiring::Absent => plan.missing.push(worktree.record.name.clone()),
            Wiring::Nothing => {}
        }
    }

    if let Some(origin) = &checked.origin {
        match decide_origin(dest, origin, manifest, unpacked) {
            Wiring::Wire(pair) => plan.pairs.push(pair),
            Wiring::Occupied(conflict) => plan.conflicted.push(conflict),
            // A repository that is not beside the restored root leaves the
            // checkout with no repository at all, which is worth more than a
            // line in a list of names.
            Wiring::Absent => plan.missing_parent = Some(origin.origin.parent_root.clone()),
            Wiring::Nothing => {}
        }
    }

    plan
}

/// Decide one registered worktree's wiring — layouts 1 and 2.
fn decide_worktree(
    dest: &Path,
    worktree: &CheckedWorktree<'_>,
    manifest: &Manifest,
    unpacked: bool,
) -> Wiring {
    let admin = worktree
        .name
        .join_onto(&dest.join(".git").join("worktrees"));

    if let Some(rel) = &worktree.path {
        // Case 1: both halves are in this pack, so both pointer files are ones
        // this restore just wrote. That is only true of a location that stays
        // inside the destination, which is what `rel` being a `Contained`
        // establishes — an absolute or `..`-bearing location was refused
        // before the payload was touched, rather than aiming these writes at
        // whatever occupies it.
        let worktree_root = rel.join_onto(dest);
        if unpacked && (!admin.is_dir() || !worktree_root.is_dir()) {
            // Neither made it into the payload after all; nothing to repair.
            return Wiring::Nothing;
        }
        return Wiring::Wire(PointerPair {
            name: worktree.record.name.clone(),
            admin,
            dot_git: worktree_root.join(".git"),
        });
    }

    // Case 2: the checkout is not in this pack. It may still be on this
    // machine — restored from its own pack, or never moved at all.
    let Some(candidate) =
        relocate_beside(&manifest.source_root, dest, &worktree.record.source_path)
    else {
        return Wiring::Absent;
    };
    let dot_git = candidate.join(".git");
    if !dot_git.exists() || (unpacked && !admin.is_dir()) {
        return Wiring::Absent;
    }
    // Occupancy alone is not identity: whatever sits at the candidate path
    // has to be confirmed as *this* worktree's checkout before either
    // pointer is written, or the wiring would break someone else's project
    // to repair this one.
    //
    // A `.git` *directory* there is an independent repository. A `.git`
    // file is a worktree checkout of *some* repository — ours only if its
    // pointer names this worktree's admin directory, at the old location
    // (not yet wired) or the new one (already wired; re-wiring is
    // idempotent).
    if dot_git.is_dir() {
        return Wiring::Occupied(WorktreeConflict {
            name: worktree.record.name.clone(),
            path: candidate.display().to_string(),
            found: "an independent repository — its `.git` is a directory".to_string(),
        });
    }
    let old_admin = worktree.name.join_onto(
        &Path::new(&manifest.source_root)
            .join(".git")
            .join("worktrees"),
    );
    match pointer_target(&dot_git) {
        Some(claimed) if same_place(&claimed, &old_admin) || same_place(&claimed, &admin) => {
            Wiring::Wire(PointerPair {
                name: worktree.record.name.clone(),
                admin,
                dot_git,
            })
        }
        Some(claimed) => Wiring::Occupied(WorktreeConflict {
            name: worktree.record.name.clone(),
            path: candidate.display().to_string(),
            found: format!(
                "a worktree of a different repository — its `.git` names {}",
                claimed.display()
            ),
        }),
        None => Wiring::Occupied(WorktreeConflict {
            name: worktree.record.name.clone(),
            path: candidate.display().to_string(),
            found: "an unreadable or unrecognized `.git` file".to_string(),
        }),
    }
}

/// Decide the wiring when this pack *is* a worktree — layout 3.
///
/// The same identity rule as case 2, mirrored: the admin directory found beside
/// the restored root is ours only if its `gitdir` names this checkout, at the
/// old location or the new one.
fn decide_origin(
    dest: &Path,
    origin: &CheckedOrigin<'_>,
    manifest: &Manifest,
    unpacked: bool,
) -> Wiring {
    let dot_git = dest.join(".git");
    let old_dot_git = Path::new(&manifest.source_root).join(".git");
    let admin = relocate_beside(&manifest.source_root, dest, &origin.origin.parent_root)
        .map(|root| origin.name.join_onto(&root.join(".git").join("worktrees")))
        .filter(|admin| admin.is_dir());

    let Some(admin) = admin else {
        return Wiring::Absent;
    };

    match pointer_target(&admin.join("gitdir")) {
        Some(claimed) if same_place(&claimed, &old_dot_git) || same_place(&claimed, &dot_git) => {
            if !unpacked || dot_git.is_file() {
                Wiring::Wire(PointerPair {
                    name: origin.origin.name.clone(),
                    admin,
                    dot_git,
                })
            } else {
                Wiring::Absent
            }
        }
        claimed => Wiring::Occupied(WorktreeConflict {
            name: origin.origin.name.clone(),
            path: admin.display().to_string(),
            found: match claimed {
                Some(other) => format!(
                    "a same-named worktree of a different checkout — its `gitdir` names {}",
                    other.display()
                ),
                None => "an admin directory with no readable `gitdir`".to_string(),
            },
        }),
    }
}

/// Read a worktree pointer file and return the path it names.
///
/// Handles both halves of the wiring: a checkout's `.git` file
/// (`gitdir: <path>`) and an admin directory's `gitdir` file (the bare path).
fn pointer_target(file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let trimmed = text.trim();
    let path = trimmed
        .strip_prefix("gitdir:")
        .map(str::trim)
        .unwrap_or(trimmed);
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Whether two recorded paths name the same place.
///
/// Resolved against the filesystem where possible, so a path git recorded
/// through a symlinked prefix still matches the canonical form the manifest
/// carries. A path that no longer exists falls back to lexical comparison,
/// which is the best that can be done for a pointer aimed at another machine.
fn same_place(claimed: &Path, expected: &Path) -> bool {
    canonicalize_or(claimed) == canonicalize_or(expected)
}

/// Re-aim an absolute path that sat beside the source root at the restored root.
///
/// `~/projects/proj` restored to `/backup/proj` puts its sibling
/// `~/projects/proj-feature` at `/backup/proj-feature`. Restoring in place is
/// the same computation with a zero delta, so no special case is needed for it.
///
/// Yields `None` for a path that was not under the source root's parent: a
/// worktree kept somewhere unrelated moves independently of the project, and
/// this has no way to know where it went.
fn relocate_beside(source_root: &str, dest: &Path, original: &str) -> Option<PathBuf> {
    let source_parent = Path::new(source_root).parent()?;
    let rel = Path::new(original).strip_prefix(source_parent).ok()?;
    Some(dest.parent()?.join(rel))
}

/// Write both halves of every planned pair.
///
/// Returns the names wired up, which is every pair: a pair that could not be
/// wired was already excluded during planning.
fn apply_worktree_plan(plan: &WorktreePlan) -> Result<Vec<String>, PackError> {
    let mut rewritten = Vec::new();
    for pair in &plan.pairs {
        std::fs::write(
            pair.admin.join("gitdir"),
            format!("{}\n", pair.dot_git.display()),
        )?;
        std::fs::write(&pair.dot_git, format!("gitdir: {}\n", pair.admin.display()))?;
        rewritten.push(pair.name.clone());
    }
    Ok(rewritten)
}

/// Whether a restored symlink points at something that does not exist here.
fn is_dangling(dest: &Path, record: &SymlinkRecord) -> bool {
    let link = dest.join(&record.path);
    if !link.is_symlink() {
        // Not restored at all; not this check's concern.
        return false;
    }
    !link.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create::{CreateOptions, create};
    use std::fs;
    use tempfile::TempDir;

    fn touch(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(path, body).expect("write");
    }

    /// A pack round-trips: every packed file comes back with its contents.
    #[test]
    fn test_round_trip_preserves_content() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("src/main.rs"), "fn main() {}");
        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        touch(&root.join("workspace/journal.md"), "# journal\n");
        touch(&root.join("workspace/.journal.db"), "sqlite");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("restored");
        let report = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert_eq!(
            fs::read_to_string(dest.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
        assert_eq!(
            fs::read_to_string(dest.join(".git/HEAD")).expect("read"),
            "ref: refs/heads/main\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join("workspace/.journal.db")).expect("read"),
            "sqlite",
            "local state must survive the round trip"
        );
        assert!(report.entries_written > 0);
    }

    /// An existing destination is refused unless `force` is set.
    #[test]
    fn test_restore_refuses_existing_destination() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("existing");
        fs::create_dir_all(&dest).expect("mkdir");

        assert!(matches!(
            restore(&RestoreOptions::new(&out, &dest)),
            Err(PackError::DestinationExists(_))
        ));

        let forced = RestoreOptions {
            force: true,
            ..RestoreOptions::new(&out, &dest)
        };
        restore(&forced).expect("force should proceed");
        assert!(dest.join("a.txt").is_file());
    }

    /// Worktree pointers are rewritten to the new root, not left aimed at the
    /// machine the pack came from.
    #[test]
    fn test_restore_rewrites_worktree_pointers() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");

        let wt = root.join(".worktrees/feature");
        touch(&wt.join("file.txt"), "work");
        let admin = root.join(".git/worktrees/feature");
        fs::create_dir_all(&admin).expect("mkdir");
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).expect("write");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .expect("write");
        fs::write(admin.join("commondir"), "../..\n").expect("write");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("moved");
        let report = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert_eq!(report.rewritten_worktrees, vec!["feature".to_string()]);

        let new_admin_gitdir =
            fs::read_to_string(dest.join(".git/worktrees/feature/gitdir")).expect("read");
        let new_dot_git = fs::read_to_string(dest.join(".worktrees/feature/.git")).expect("read");

        let dest_real = fs::canonicalize(&dest).expect("canonicalize");
        assert!(
            new_admin_gitdir
                .trim()
                .starts_with(&dest_real.to_string_lossy().to_string()),
            "gitdir must point into the new root, got {new_admin_gitdir}"
        );
        assert!(
            new_dot_git
                .trim()
                .contains(&dest_real.to_string_lossy().to_string()),
            "worktree .git must point into the new root, got {new_dot_git}"
        );
        assert!(
            !new_admin_gitdir.contains("/proj/"),
            "stale source path must not survive: {new_admin_gitdir}"
        );
    }

    // ------------------------------------------------------------------
    // worktrees living beside the root
    //
    // `git worktree add ../name` is the layout in the field, and it splits a
    // project across two packs. Neither pack can be restored into a working
    // state alone; the pair has to find each other.
    // ------------------------------------------------------------------

    /// Build `<base>/proj` with a worktree registered at `<base>/proj-feature`,
    /// wired the way git wires it: two absolute paths pointing at each other.
    fn sibling_worktree(base: &Path) -> (PathBuf, PathBuf) {
        let root = base.join("proj");
        let wt = base.join("proj-feature");
        let admin = root.join(".git/worktrees/feature");

        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        fs::create_dir_all(&admin).expect("mkdir");
        fs::write(admin.join("commondir"), "../..\n").expect("write");
        touch(&wt.join("work.txt"), "w");

        // Both halves name absolute paths on this machine.
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .expect("write");
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).expect("write");

        (root, wt)
    }

    fn pack(root: &Path, out: &Path) {
        create(&CreateOptions::new(root, out, "0.14.0")).expect("create");
    }

    /// Reading a pointer file back with its trailing newline removed.
    fn pointer(path: &Path) -> String {
        fs::read_to_string(path).expect("read").trim().to_string()
    }

    /// The headline case: a project and its sibling worktree are packed
    /// separately, restored side by side somewhere new, and end up wired to
    /// each other there — not to the machine they came from.
    #[test]
    fn test_restore_wires_sibling_worktree_into_new_location() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        let wt_pack = dir.path().join("proj-feature.pack");
        pack(&root, &root_pack);
        pack(&wt, &wt_pack);

        // Somewhere entirely new, worktree first.
        let moved = dir.path().join("moved");
        let new_wt = moved.join("proj-feature");
        let new_root = moved.join("proj");

        let wt_report = restore(&RestoreOptions::new(&wt_pack, &new_wt)).expect("restore worktree");
        // Its repository is not here yet, and saying so is the point.
        assert!(wt_report.rewritten_worktrees.is_empty());
        let source_root = fs::canonicalize(&root)
            .expect("canonicalize")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            wt_report.missing_worktree_parent.as_deref(),
            Some(source_root.as_str()),
            "the report must name the repository this checkout belongs to"
        );
        assert!(wt_report.needs_attention());

        // The repository lands beside it, and the pair is wired up.
        let root_report =
            restore(&RestoreOptions::new(&root_pack, &new_root)).expect("restore root");
        assert_eq!(root_report.rewritten_worktrees, vec!["feature".to_string()]);
        assert!(root_report.missing_worktrees.is_empty());

        let real_root = fs::canonicalize(&new_root).expect("canonicalize");
        let real_wt = fs::canonicalize(&new_wt).expect("canonicalize");
        assert_eq!(
            pointer(&real_root.join(".git/worktrees/feature/gitdir")),
            real_wt.join(".git").display().to_string(),
            "the repository must name the worktree where it now is"
        );
        assert_eq!(
            pointer(&real_wt.join(".git")),
            format!(
                "gitdir: {}",
                real_root.join(".git/worktrees/feature").display()
            ),
            "and the worktree must name the repository where it now is"
        );
    }

    /// The same pair, restored repository-first. Whichever pack lands second
    /// completes the wiring, so the operator does not have to know an order.
    #[test]
    fn test_restore_wiring_is_order_independent() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        let wt_pack = dir.path().join("proj-feature.pack");
        pack(&root, &root_pack);
        pack(&wt, &wt_pack);

        let moved = dir.path().join("moved");
        let new_root = moved.join("proj");
        let new_wt = moved.join("proj-feature");

        // Repository first: the checkout is not here, so it is reported.
        let first = restore(&RestoreOptions::new(&root_pack, &new_root)).expect("restore root");
        assert!(first.rewritten_worktrees.is_empty());
        assert_eq!(first.missing_worktrees, vec!["feature".to_string()]);

        // Checkout second: it finds the repository beside it.
        let second = restore(&RestoreOptions::new(&wt_pack, &new_wt)).expect("restore worktree");
        assert_eq!(second.rewritten_worktrees, vec!["feature".to_string()]);
        assert!(second.missing_worktree_parent.is_none());

        let real_root = fs::canonicalize(&new_root).expect("canonicalize");
        let real_wt = fs::canonicalize(&new_wt).expect("canonicalize");
        assert_eq!(
            pointer(&real_root.join(".git/worktrees/feature/gitdir")),
            real_wt.join(".git").display().to_string()
        );
        assert_eq!(
            pointer(&real_wt.join(".git")),
            format!(
                "gitdir: {}",
                real_root.join(".git/worktrees/feature").display()
            )
        );
    }

    /// Re-restoring the repository over itself once the checkout is in place
    /// repairs the wiring — the operator's way out of having restored in an
    /// order that left it half-attached.
    #[test]
    fn test_forced_re_restore_repairs_existing_sibling() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        let wt_pack = dir.path().join("proj-feature.pack");
        pack(&root, &root_pack);
        pack(&wt, &wt_pack);

        let moved = dir.path().join("moved");
        let new_root = moved.join("proj");
        restore(&RestoreOptions::new(&root_pack, &new_root)).expect("restore root");
        restore(&RestoreOptions::new(&wt_pack, moved.join("proj-feature")))
            .expect("restore worktree");

        // The repository's own pointer is now stale — it was written before the
        // checkout existed. A forced re-restore is what fixes it.
        let again = restore(&RestoreOptions {
            force: true,
            ..RestoreOptions::new(&root_pack, &new_root)
        })
        .expect("re-restore");

        assert_eq!(again.rewritten_worktrees, vec!["feature".to_string()]);
        assert!(
            again.missing_worktrees.is_empty(),
            "a checkout that is right there must not be reported missing"
        );

        let real_root = fs::canonicalize(&new_root).expect("canonicalize");
        let gitdir = pointer(&real_root.join(".git/worktrees/feature/gitdir"));
        assert!(
            !gitdir.contains("/projects/"),
            "the source machine's path must not survive: {gitdir}"
        );
    }

    /// A checkout that is nowhere on this machine stays reported, not silently
    /// counted as repaired.
    #[test]
    fn test_restore_reports_sibling_worktree_that_is_absent() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, _wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        pack(&root, &root_pack);

        let report = restore(&RestoreOptions::new(
            &root_pack,
            dir.path().join("elsewhere/proj"),
        ))
        .expect("restore");

        assert_eq!(report.missing_worktrees, vec!["feature".to_string()]);
        assert!(report.rewritten_worktrees.is_empty());
        assert!(report.needs_attention());
    }

    /// An unrelated repository sitting at the path the worktree would occupy is
    /// left alone and reported as a conflict — not as missing, which would
    /// advise restoring a pack on top of it. Its `.git` is a directory, and
    /// overwriting it with a pointer file would destroy a repository to repair
    /// a different one.
    #[test]
    fn test_restore_will_not_clobber_a_repository_at_the_sibling_path() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, _wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        pack(&root, &root_pack);

        // A real repository, not a worktree, where the worktree used to be.
        let moved = dir.path().join("moved");
        let squatter = moved.join("proj-feature");
        touch(&squatter.join(".git/HEAD"), "ref: refs/heads/main\n");

        let report =
            restore(&RestoreOptions::new(&root_pack, moved.join("proj"))).expect("restore");

        assert!(report.rewritten_worktrees.is_empty());
        assert!(report.missing_worktrees.is_empty());
        assert_eq!(report.conflicting_worktrees.len(), 1);
        let conflict = &report.conflicting_worktrees[0];
        assert_eq!(conflict.name, "feature");
        assert!(
            conflict.found.contains("independent repository"),
            "the report must say what is sitting there, got {:?}",
            conflict.found
        );
        assert!(report.needs_attention());
        assert!(
            squatter.join(".git").is_dir(),
            "the unrelated repository must survive untouched"
        );
    }

    /// A same-named worktree belonging to a *different* repository at the
    /// counterpart path is not wired: its `.git` names someone else's admin
    /// directory, and rewriting it would hijack that repository's worktree.
    #[test]
    fn test_restore_will_not_rewire_a_foreign_worktree_at_the_sibling_path() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, _wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        pack(&root, &root_pack);

        // A worktree checkout of another repository, where ours would be.
        let other_admin = dir.path().join("other/.git/worktrees/feature");
        fs::create_dir_all(&other_admin).expect("mkdir");
        let moved = dir.path().join("moved");
        let squatter = moved.join("proj-feature");
        let original_pointer = format!("gitdir: {}\n", other_admin.display());
        touch(&squatter.join(".git"), &original_pointer);

        let report =
            restore(&RestoreOptions::new(&root_pack, moved.join("proj"))).expect("restore");

        assert!(report.rewritten_worktrees.is_empty());
        assert_eq!(report.conflicting_worktrees.len(), 1);
        assert!(
            report.conflicting_worktrees[0]
                .found
                .contains("different repository"),
            "got {:?}",
            report.conflicting_worktrees[0].found
        );
        assert_eq!(
            fs::read_to_string(squatter.join(".git")).expect("read"),
            original_pointer,
            "the foreign worktree's pointer must survive untouched"
        );
    }

    /// The mirrored collision: this pack is a worktree, and the repository
    /// found beside it has a same-named worktree that belongs to a different
    /// checkout. Its admin `gitdir` is not overwritten.
    #[test]
    fn test_restore_will_not_claim_a_foreign_admin_directory() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (_root, wt) = sibling_worktree(&src);

        let wt_pack = dir.path().join("proj-feature.pack");
        pack(&wt, &wt_pack);

        // At the destination, `proj` is a different repository that happens to
        // have its own worktree named `feature`, checked out somewhere else.
        let moved = dir.path().join("moved");
        let foreign_admin = moved.join("proj/.git/worktrees/feature");
        fs::create_dir_all(&foreign_admin).expect("mkdir");
        let elsewhere = dir.path().join("elsewhere/checkout");
        fs::create_dir_all(&elsewhere).expect("mkdir");
        let original_gitdir = format!("{}\n", elsewhere.join(".git").display());
        fs::write(foreign_admin.join("gitdir"), &original_gitdir).expect("write");

        let report =
            restore(&RestoreOptions::new(&wt_pack, moved.join("proj-feature"))).expect("restore");

        assert!(report.rewritten_worktrees.is_empty());
        assert_eq!(report.conflicting_worktrees.len(), 1);
        assert!(
            report.conflicting_worktrees[0]
                .found
                .contains("different checkout"),
            "got {:?}",
            report.conflicting_worktrees[0].found
        );
        assert!(report.missing_worktree_parent.is_none());
        assert_eq!(
            fs::read_to_string(foreign_admin.join("gitdir")).expect("read"),
            original_gitdir,
            "the foreign admin directory must survive untouched"
        );
    }

    /// A worktree kept somewhere unrelated to the project moves independently,
    /// and this has no way to know where. It is reported, never guessed at.
    #[test]
    fn test_restore_does_not_guess_at_a_distant_worktree() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("projects/proj");
        let far = dir.path().join("somewhere/else/wt");
        let admin = root.join(".git/worktrees/far");

        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        fs::create_dir_all(&admin).expect("mkdir");
        touch(&far.join(".keep"), "");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", far.join(".git").display()),
        )
        .expect("write");
        fs::write(far.join(".git"), format!("gitdir: {}\n", admin.display())).expect("write");

        let out = dir.path().join("proj.pack");
        pack(&root, &out);

        let report =
            restore(&RestoreOptions::new(&out, dir.path().join("moved/proj"))).expect("restore");

        assert_eq!(report.missing_worktrees, vec!["far".to_string()]);
        assert!(report.rewritten_worktrees.is_empty());
    }

    /// The dry run predicts the sibling wiring, and the real restore agrees.
    #[test]
    fn test_dry_run_predicts_sibling_wiring() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (root, wt) = sibling_worktree(&src);

        let root_pack = dir.path().join("proj.pack");
        let wt_pack = dir.path().join("proj-feature.pack");
        pack(&root, &root_pack);
        pack(&wt, &wt_pack);

        let moved = dir.path().join("moved");
        restore(&RestoreOptions::new(&wt_pack, moved.join("proj-feature")))
            .expect("restore worktree");

        let new_root = moved.join("proj");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&root_pack, &new_root)
        })
        .expect("dry run");

        assert_eq!(predicted.rewritten_worktrees, vec!["feature".to_string()]);
        assert!(!new_root.exists(), "still nothing written");

        let actual = restore(&RestoreOptions::new(&root_pack, &new_root)).expect("restore");
        assert_eq!(predicted.rewritten_worktrees, actual.rewritten_worktrees);
        assert_eq!(predicted.missing_worktrees, actual.missing_worktrees);
    }

    /// A symlink whose target is gone is restored and reported, not hidden.
    #[cfg(unix)]
    #[test]
    fn test_restore_reports_dangling_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        let vanishing = dir.path().join("vanishing");
        fs::create_dir_all(&vanishing).expect("mkdir");
        touch(&vanishing.join("target.md"), "t");
        std::os::unix::fs::symlink(vanishing.join("target.md"), root.join("link.md"))
            .expect("symlink");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        // The link target disappears before the restore.
        fs::remove_dir_all(&vanishing).expect("rm");

        let dest = dir.path().join("restored");
        let report = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert!(dest.join("link.md").is_symlink(), "link itself is restored");
        assert_eq!(report.dangling_symlinks.len(), 1);
        assert_eq!(report.dangling_symlinks[0].path, "link.md");
        assert!(report.needs_attention());
    }

    /// A symlink whose target still exists is not reported as dangling.
    #[cfg(unix)]
    #[test]
    fn test_restore_does_not_report_live_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("real.txt"), "r");
        std::os::unix::fs::symlink("real.txt", root.join("rel-link")).expect("symlink");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("restored");
        let report = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert!(report.dangling_symlinks.is_empty());
    }

    // ------------------------------------------------------------------
    // dry run
    // ------------------------------------------------------------------

    /// A dry run creates nothing at all, not even the destination directory.
    #[test]
    fn test_dry_run_writes_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("nowhere");
        let opts = RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        };
        let report = restore(&opts).expect("dry run");

        assert!(report.dry_run);
        assert!(!dest.exists(), "dry run must not create the destination");
        assert!(
            report.entries_written > 0,
            "it still counts what would land"
        );
        assert!(!report.destination_exists);
        assert!(report.would_overwrite.is_empty());
        assert!(report.would_remain.is_empty());
    }

    /// An existing destination is previewable without `--force`, and the split
    /// between "replaced" and "remains" is what makes the overwrite semantics
    /// legible before committing to them.
    #[test]
    fn test_dry_run_splits_existing_destination() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("shared.txt"), "from pack");
        touch(&root.join("only-in-pack.txt"), "new");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("existing");
        touch(&dest.join("shared.txt"), "old content");
        touch(&dest.join("only-in-dest.txt"), "leftover");

        // No force, and yet the preview succeeds — refusing here would defeat
        // the purpose of asking what would happen.
        let opts = RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        };
        let report = restore(&opts).expect("dry run over existing dest");

        assert!(report.destination_exists);
        assert_eq!(report.would_overwrite, vec!["shared.txt".to_string()]);
        assert_eq!(report.would_remain, vec!["only-in-dest.txt".to_string()]);
        assert!(report.needs_attention());

        // And the destination is untouched by the preview itself.
        assert_eq!(
            fs::read_to_string(dest.join("shared.txt")).expect("read"),
            "old content"
        );
    }

    /// The prediction matches what the real restore then does.
    #[test]
    fn test_dry_run_agrees_with_real_restore() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("sub/b.txt"), "b");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("dest");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        })
        .expect("dry run");

        let actual = restore(&RestoreOptions::new(&out, &dest)).expect("real restore");

        assert_eq!(
            predicted.entries_written, actual.entries_written,
            "a dry run that miscounts is worse than none"
        );
        assert_eq!(predicted.rewritten_worktrees, actual.rewritten_worktrees);
        assert_eq!(
            predicted.dangling_symlinks.len(),
            actual.dangling_symlinks.len()
        );
    }

    /// A dangling symlink is predicted before the link exists.
    #[cfg(unix)]
    #[test]
    fn test_dry_run_predicts_dangling_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        let vanishing = dir.path().join("vanishing");
        fs::create_dir_all(&vanishing).expect("mkdir");
        touch(&vanishing.join("t.md"), "t");
        std::os::unix::fs::symlink(vanishing.join("t.md"), root.join("link.md")).expect("symlink");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");
        fs::remove_dir_all(&vanishing).expect("rm");

        let dest = dir.path().join("dest");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        })
        .expect("dry run");

        assert_eq!(predicted.dangling_symlinks.len(), 1);
        assert_eq!(predicted.dangling_symlinks[0].path, "link.md");
        assert!(!dest.exists(), "still nothing written");

        // The real restore then agrees.
        let actual = restore(&RestoreOptions::new(&out, &dest)).expect("restore");
        assert_eq!(actual.dangling_symlinks.len(), 1);
    }

    /// A relative link that stays inside the project is not predicted dangling.
    #[cfg(unix)]
    #[test]
    fn test_dry_run_does_not_predict_live_relative_link() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        touch(&root.join("real.txt"), "r");
        std::os::unix::fs::symlink("real.txt", root.join("rel-link")).expect("symlink");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("dest");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        })
        .expect("dry run");

        assert!(
            predicted.dangling_symlinks.is_empty(),
            "a link resolving inside the restored tree is fine"
        );
    }

    /// Worktree pointer rewrites are announced ahead of time.
    #[test]
    fn test_dry_run_announces_worktree_rewrite() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        let wt = root.join(".worktrees/feature");
        touch(&wt.join("f.txt"), "w");
        let admin = root.join(".git/worktrees/feature");
        fs::create_dir_all(&admin).expect("mkdir");
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).expect("write");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .expect("write");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("dest");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        })
        .expect("dry run");

        assert_eq!(predicted.rewritten_worktrees, vec!["feature".to_string()]);
        assert!(!dest.exists());
    }

    // ------------------------------------------------------------------
    // crafted archives
    //
    // A pack is normally produced by this crate, but an archive is an untrusted
    // input the moment it arrives from elsewhere. These build the bytes by hand.
    // ------------------------------------------------------------------

    /// The smallest manifest that parses, for archives built by hand.
    const BARE_MANIFEST: &str = "\
format_version = 2
created_at = \"2026-08-10T00:00:00Z\"
source_root = \"/tmp/proj\"
project_name = \"proj\"
lds_version = \"0.15.0\"

[stats]
file_count = 0
symlink_count = 0
total_bytes = 0
";

    /// Write a hand-built archive: a v2 manifest followed by the given
    /// `(builder)` entries, all under the payload prefix already.
    fn craft_archive(path: &Path, add_entries: impl FnOnce(&mut tar::Builder<Vec<u8>>)) {
        craft_archive_with_manifest(path, BARE_MANIFEST, add_entries);
    }

    /// The same, with the manifest written out by the caller — which is how an
    /// archive lies about where its worktrees go.
    fn craft_archive_with_manifest(
        path: &Path,
        manifest: &str,
        add_entries: impl FnOnce(&mut tar::Builder<Vec<u8>>),
    ) {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(manifest.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "pack.toml", manifest.as_bytes())
            .expect("manifest entry");
        add_entries(&mut tar);
        let uncompressed = tar.into_inner().expect("finish tar");

        let file = File::create(path).expect("create archive");
        let mut encoder = zstd::stream::Encoder::new(file, 3).expect("zstd");
        std::io::Write::write_all(&mut encoder, &uncompressed).expect("write");
        encoder.finish().expect("finish zstd");
    }

    // NB: a `..` entry cannot be produced here — `tar::Builder` refuses to
    // write one — so the `PackError::EscapingArchivePath` guard is exercised
    // only against archives from other producers. The guard itself is a plain
    // component scan over `rel`; the symlink route below is the one a crafted
    // archive can actually reach through this crate's own writer.

    /// A file entry routed through an archive-planted symlink is refused, and
    /// nothing is written outside the destination.
    #[cfg(unix)]
    #[test]
    fn test_restore_refuses_write_through_planted_symlink() {
        let dir = TempDir::new().expect("tempdir");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("mkdir");

        let archive = dir.path().join("evil.pack");
        let outside_for_closure = outside.clone();
        craft_archive(&archive, |tar| {
            // payload/link -> <outside>
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            h.set_cksum();
            tar.append_link(&mut h, "payload/link", &outside_for_closure)
                .expect("symlink entry");
            // payload/link/evil.txt — through the link
            let mut h = tar::Header::new_gnu();
            h.set_size(4);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "payload/link/evil.txt", &b"pwnd"[..])
                .expect("file entry");
        });

        let dest = dir.path().join("dest");
        let err = restore(&RestoreOptions::new(&archive, &dest)).expect_err("must refuse");
        assert!(
            matches!(err, PackError::WriteThroughSymlink { .. }),
            "got {err:?}"
        );
        assert!(
            !outside.join("evil.txt").exists(),
            "the write must not have escaped through the link"
        );
    }

    /// A manifest that puts a worktree outside the destination is refused, and
    /// the file it aimed at is untouched.
    ///
    /// The entry names in the payload were always checked; this is the other
    /// half of the archive making the same claim. `dest.join(path)` with an
    /// absolute `path` discards the destination entirely, so the wiring would
    /// have written `gitdir: …` over another project's `.git`.
    #[test]
    fn test_restore_refuses_worktree_path_pointing_outside() {
        let dir = TempDir::new().expect("tempdir");
        let victim = dir.path().join("victim");
        fs::create_dir_all(&victim).expect("mkdir");
        let victim_git = victim.join(".git");
        fs::write(&victim_git, "gitdir: /somewhere/real\n").expect("write");

        let manifest = format!(
            "{BARE_MANIFEST}
[[worktrees]]
name = \"feature\"
path = \"{}\"
source_path = \"/tmp/proj/.worktrees/feature\"
included = true
",
            victim.display()
        );

        let archive = dir.path().join("evil.pack");
        craft_archive_with_manifest(&archive, &manifest, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "payload/a.txt", &b"a"[..])
                .expect("file entry");
        });

        let dest = dir.path().join("dest");
        let err = restore(&RestoreOptions::new(&archive, &dest)).expect_err("must refuse");
        assert!(
            matches!(err, PackError::EscapingManifestPath { ref field, .. } if field == "worktrees[].path"),
            "got {err:?}"
        );
        assert_eq!(
            fs::read_to_string(&victim_git).expect("read"),
            "gitdir: /somewhere/real\n",
            "the other project's pointer must be exactly as it was"
        );
        assert!(
            !dest.exists(),
            "the manifest is checked before the payload is touched"
        );
    }

    /// A worktree name is one directory under `.git/worktrees/`; one that walks
    /// out of there is refused.
    #[test]
    fn test_restore_refuses_worktree_name_pointing_outside() {
        let dir = TempDir::new().expect("tempdir");
        let manifest = format!(
            "{BARE_MANIFEST}
[[worktrees]]
name = \"../../../escape\"
path = \".worktrees/feature\"
source_path = \"/tmp/proj/.worktrees/feature\"
included = true
"
        );

        let archive = dir.path().join("evil.pack");
        craft_archive_with_manifest(&archive, &manifest, |_| {});

        let dest = dir.path().join("dest");
        let err = restore(&RestoreOptions::new(&archive, &dest)).expect_err("must refuse");
        assert!(
            matches!(err, PackError::EscapingManifestPath { ref field, .. } if field == "worktrees[].name"),
            "got {err:?}"
        );
    }

    /// A dry run refuses the same archive a restore would, rather than
    /// describing an operation that is going to abort.
    #[test]
    fn test_dry_run_refuses_what_restore_refuses() {
        let dir = TempDir::new().expect("tempdir");
        let manifest = format!(
            "{BARE_MANIFEST}
[[worktrees]]
name = \"feature\"
path = \"../outside\"
source_path = \"/tmp/proj/.worktrees/feature\"
included = true
"
        );

        let archive = dir.path().join("evil.pack");
        craft_archive_with_manifest(&archive, &manifest, |_| {});

        let err = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&archive, dir.path().join("dest"))
        })
        .expect_err("must refuse");
        assert!(
            matches!(err, PackError::EscapingManifestPath { .. }),
            "got {err:?}"
        );
    }

    /// A hard link is reported with the command that would create it, and is
    /// not created.
    ///
    /// The target names a file on this machine that the pack does not carry, so
    /// there is nothing to check it against; creating the link would publish
    /// that file into the restored tree under a name the archive chose.
    #[cfg(unix)]
    #[test]
    fn test_restore_reports_hard_link_without_creating_it() {
        let dir = TempDir::new().expect("tempdir");
        let secret = dir.path().join("private.key");
        fs::write(&secret, "PRIVATE").expect("write");

        let archive = dir.path().join("linky.pack");
        let secret_for_closure = secret.clone();
        craft_archive(&archive, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_link(&mut h, "payload/borrowed", &secret_for_closure)
                .expect("hard link entry");
        });

        let dest = dir.path().join("dest");
        let report = restore(&RestoreOptions::new(&archive, &dest)).expect("restore");

        assert!(
            !dest.join("borrowed").exists(),
            "the link must not have been created"
        );
        assert_eq!(report.hard_links_not_created.len(), 1);
        let link = &report.hard_links_not_created[0];
        assert_eq!(link.path, "borrowed");
        assert_eq!(link.target, secret.display().to_string());
        assert!(
            link.command.starts_with("ln '"),
            "the report has to carry a runnable command, got {}",
            link.command
        );
        assert!(link.command.contains(&secret.display().to_string()));
        assert!(
            report.needs_attention(),
            "a path the archive listed and the restore did not create is not silent"
        );
    }

    /// A hard link naming another entry in the same pack — what a tar writer
    /// produces for a project that contains hard links — gets a command that
    /// points at where that entry landed, not at the archive-relative path.
    ///
    /// Left as written it would read `ln 'payload/b.txt' …`, which resolves
    /// against whatever directory the operator happens to be in.
    #[cfg(unix)]
    #[test]
    fn test_hard_link_into_the_payload_resolves_to_the_restored_file() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("linky.pack");
        craft_archive(&archive, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "payload/b.txt", &b"b\n"[..])
                .expect("file entry");

            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_link(&mut h, "payload/a.txt", "payload/b.txt")
                .expect("hard link entry");
        });

        let dest = dir.path().join("dest");
        let report = restore(&RestoreOptions::new(&archive, &dest)).expect("restore");

        let link = &report.hard_links_not_created[0];
        assert_eq!(
            link.target, "payload/b.txt",
            "the target is reported as the archive wrote it"
        );
        assert_eq!(
            link.command,
            format!(
                "ln {} {}",
                shell_quote(&report.dest.join("b.txt").display().to_string()),
                shell_quote(&report.dest.join("a.txt").display().to_string())
            ),
            "but the command has to name the file that actually landed"
        );
        assert!(dest.join("b.txt").is_file(), "the real entry is restored");
        assert!(!dest.join("a.txt").exists());
    }

    /// A target that is not in the payload is left exactly as the archive wrote
    /// it — rewriting it would invent a claim the archive did not make.
    #[cfg(unix)]
    #[test]
    fn test_hard_link_outside_the_payload_keeps_its_target() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("linky.pack");
        craft_archive(&archive, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_link(&mut h, "payload/borrowed", "/etc/hosts")
                .expect("hard link entry");
        });

        let dest = dir.path().join("dest");
        let report = restore(&RestoreOptions::new(&archive, &dest)).expect("restore");

        let link = &report.hard_links_not_created[0];
        assert_eq!(link.target, "/etc/hosts");
        assert!(
            link.command.contains("'/etc/hosts'"),
            "got {}",
            link.command
        );
    }

    /// The dry run names hard links too — a prediction that omitted them would
    /// promise a file the restore is not going to create.
    #[cfg(unix)]
    #[test]
    fn test_dry_run_reports_hard_link() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("elsewhere.txt");
        fs::write(&target, "x").expect("write");

        let archive = dir.path().join("linky.pack");
        let target_for_closure = target.clone();
        craft_archive(&archive, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_link(&mut h, "payload/borrowed", &target_for_closure)
                .expect("hard link entry");
        });

        let dest = dir.path().join("dest");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("dry run");

        assert_eq!(predicted.hard_links_not_created.len(), 1);
        assert_eq!(predicted.hard_links_not_created[0].path, "borrowed");
        assert_eq!(
            predicted.entries_written, 0,
            "a hard link is not an entry that will be written"
        );
        assert!(!dest.exists());
    }

    /// An entry type this crate never writes and a restore should not
    /// materialize refuses the archive rather than falling through to tar's
    /// "unrecognized means regular file" default.
    #[test]
    fn test_restore_refuses_device_entry() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("odd.pack");
        craft_archive(&archive, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Fifo);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "payload/pipe", &b""[..])
                .expect("fifo entry");
        });

        let dest = dir.path().join("dest");
        let err = restore(&RestoreOptions::new(&archive, &dest)).expect_err("must refuse");
        assert!(
            matches!(err, PackError::UnusableArchiveEntry { ref kind, .. } if kind == "named pipe"),
            "got {err:?}"
        );
    }

    /// A dry run and the restore it predicts agree on where the destination is,
    /// even when the destination does not exist yet and its parent is a link.
    ///
    /// The prediction used to canonicalize a directory that was not there, fail,
    /// and keep the path as written — so it looked for sibling worktrees beside
    /// a path the restore would never use.
    #[cfg(unix)]
    #[test]
    fn test_dry_run_and_restore_agree_on_the_destination() {
        let dir = TempDir::new().expect("tempdir");
        let real = dir.path().join("real");
        fs::create_dir_all(&real).expect("mkdir");
        let via_link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &via_link).expect("symlink");

        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        // Through the link, into a directory that does not exist yet.
        let dest = via_link.join("restored");
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&out, &dest)
        })
        .expect("dry run");

        // The shape the fix addresses, asserted while it still holds:
        // canonicalizing a directory that is not there fails, and the old
        // fallback was the path exactly as the caller typed it.
        assert!(fs::canonicalize(&dest).is_err());
        assert_ne!(
            predicted.dest, dest,
            "the prediction has to resolve past the path as typed"
        );

        let actual = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert_eq!(
            predicted.dest, actual.dest,
            "a prediction about another directory is not a prediction"
        );
        assert_eq!(
            actual.dest,
            fs::canonicalize(&real)
                .expect("canonicalize")
                .join("restored"),
            "both must resolve through the link"
        );
    }

    /// A manifest larger than the read limit refuses the archive instead of
    /// allocating whatever the archive asked for.
    #[test]
    fn test_inspect_refuses_an_oversized_manifest() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("bomb.pack");

        // Compresses to almost nothing and expands past the limit — the shape
        // of the problem, in miniature.
        let bloat = "# ".repeat(40 * 1024 * 1024);
        let manifest = format!("{BARE_MANIFEST}{bloat}");
        craft_archive_with_manifest(&archive, &manifest, |_| {});

        let err =
            restore(&RestoreOptions::new(&archive, dir.path().join("dest"))).expect_err("refuse");
        assert!(
            matches!(err, PackError::ManifestTooLarge { .. }),
            "got {err:?}"
        );
    }

    /// Skipped secrets and caches are carried into the report so the operator
    /// learns what still needs doing.
    #[test]
    fn test_restore_report_carries_skips() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join(".env"), "S=1");
        touch(&root.join("target/x"), "bin");

        let out = dir.path().join("proj.pack");
        create(&CreateOptions::new(&root, &out, "0.13.3")).expect("create");

        let dest = dir.path().join("restored");
        let report = restore(&RestoreOptions::new(&out, &dest)).expect("restore");

        assert!(report.secrets_not_carried.iter().any(|s| s.path == ".env"));
        assert!(report.regenerable_caches.iter().any(|s| s.path == "target"));
        assert!(!dest.join(".env").exists());
        assert!(report.needs_attention());
    }

    // ------------------------------------------------------------------
    // needs_attention keeps its meaning
    //
    // `needs_attention` used to be a hand-written disjunction over the report's
    // lists and is now `!attention.is_empty()`. For an archive written before
    // trailers there is nothing for the trailer to add, so the two have to agree
    // on every report. The old formula is copied here as the oracle.
    // ------------------------------------------------------------------

    /// `RestoreReport::needs_attention` as it was at v0.24.1.
    fn old_needs_attention(r: &RestoreReport) -> bool {
        !r.dangling_symlinks.is_empty()
            || !r.missing_worktrees.is_empty()
            || !r.conflicting_worktrees.is_empty()
            || r.missing_worktree_parent.is_some()
            || !r.secrets_not_carried.is_empty()
            || !r.would_overwrite.is_empty()
            || !r.would_remain.is_empty()
            || !r.hard_links_not_created.is_empty()
    }

    /// Add a regular file entry under the payload prefix.
    fn add_file(tar: &mut tar::Builder<Vec<u8>>, path: &str, body: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, path, body).expect("file entry");
    }

    /// For a hand-built archive with no trailer, the new `needs_attention` gives
    /// the value the old formula gave, in each situation the old one had a term
    /// for, and in the clean case.
    #[test]
    fn test_needs_attention_matches_the_old_formula_without_a_trailer() {
        let dir = TempDir::new().expect("tempdir");
        let check = |label: &str, report: &RestoreReport, expected: bool| {
            assert_eq!(
                old_needs_attention(report),
                expected,
                "{label}: the oracle itself"
            );
            assert_eq!(report.needs_attention(), expected, "{label}");
            assert_eq!(
                report.outcome(),
                if expected {
                    Outcome::Attention
                } else {
                    Outcome::Success
                },
                "{label}"
            );
        };

        // Clean restore.
        let clean = dir.path().join("clean.pack");
        craft_archive(&clean, |tar| add_file(tar, "payload/a.txt", b"a"));
        let report =
            restore(&RestoreOptions::new(&clean, dir.path().join("clean-dest"))).expect("restore");
        check("clean", &report, false);

        // A dangling symlink.
        let dangling = dir.path().join("dangling.pack");
        let manifest = format!(
            "{BARE_MANIFEST}
[[symlinks]]
path = \"link\"
target = \"/nonexistent/for/this/test\"
outside_root = true
"
        );
        craft_archive_with_manifest(&dangling, &manifest, |tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            h.set_cksum();
            tar.append_link(&mut h, "payload/link", "/nonexistent/for/this/test")
                .expect("symlink entry");
        });
        let report = restore(&RestoreOptions::new(
            &dangling,
            dir.path().join("dangling-dest"),
        ))
        .expect("restore");
        assert_eq!(report.dangling_symlinks.len(), 1);
        check("dangling symlink", &report, true);

        // A secret that was not carried.
        let secret = dir.path().join("secret.pack");
        let manifest = format!(
            "{BARE_MANIFEST}
[[skipped_secret]]
path = \".env\"
reason = \"secret\"
"
        );
        craft_archive_with_manifest(&secret, &manifest, |tar| {
            add_file(tar, "payload/a.txt", b"a")
        });
        let report = restore(&RestoreOptions::new(
            &secret,
            dir.path().join("secret-dest"),
        ))
        .expect("restore");
        assert_eq!(report.secrets_not_carried.len(), 1);
        check("secret not carried", &report, true);

        // A dry run over a destination that holds files: one would be replaced.
        let collide = dir.path().join("collide.pack");
        craft_archive(&collide, |tar| add_file(tar, "payload/a.txt", b"a"));
        let dest = dir.path().join("collide-dest");
        touch(&dest.join("a.txt"), "old");
        let dry = RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&collide, &dest)
        };
        let report = restore(&dry).expect("predict");
        assert_eq!(report.would_overwrite, vec!["a.txt".to_string()]);
        check("would overwrite", &report, true);

        // A dry run where the destination holds only files the pack lacks.
        let remain = dir.path().join("remain.pack");
        craft_archive(&remain, |tar| add_file(tar, "payload/a.txt", b"a"));
        let dest = dir.path().join("remain-dest");
        touch(&dest.join("extra.txt"), "mine");
        let dry = RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&remain, &dest)
        };
        let report = restore(&dry).expect("predict");
        assert!(report.would_overwrite.is_empty());
        assert_eq!(report.would_remain, vec!["extra.txt".to_string()]);
        check("would remain", &report, true);

        // A dry run into a destination that does not exist is clean.
        let report = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&clean, dir.path().join("nowhere"))
        })
        .expect("predict");
        check("clean dry run", &report, false);

        // A worktree registered outside the root whose checkout is not here.
        let missing = dir.path().join("missing.pack");
        let manifest = format!(
            "{BARE_MANIFEST}
[[worktrees]]
name = \"far\"
source_path = \"/somewhere/unrelated/wt\"
included = false
"
        );
        craft_archive_with_manifest(&missing, &manifest, |tar| {
            add_file(tar, "payload/a.txt", b"a");
        });
        let report = restore(&RestoreOptions::new(
            &missing,
            dir.path().join("missing-dest"),
        ))
        .expect("restore");
        assert_eq!(report.missing_worktrees, vec!["far".to_string()]);
        check("missing worktree", &report, true);
    }

    /// An archive without a trailer contributes only the restore's own items:
    /// the secret from its manifest and what this machine found, never anything
    /// about paths dropped during the pack.
    #[test]
    fn test_old_archive_restore_has_no_trailer_items() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("old.pack");
        let manifest = format!(
            "{BARE_MANIFEST}
[[skipped_secret]]
path = \".env\"
reason = \"secret\"
"
        );
        craft_archive_with_manifest(&archive, &manifest, |tar| {
            add_file(tar, "payload/a.txt", b"a")
        });

        for dry_run in [false, true] {
            let report = restore(&RestoreOptions {
                dry_run,
                ..RestoreOptions::new(&archive, dir.path().join(format!("dest-{dry_run}")))
            })
            .expect("restore");
            assert_eq!(
                report.attention,
                vec![Attention::SecretNotCarried {
                    path: ".env".to_string()
                }],
                "dry_run = {dry_run}"
            );
        }
    }

    /// A trailer that is there and garbled is not a clean archive: a restore of
    /// it, real or predicted, still succeeds, and says it could not read the
    /// record of what the pack lost.
    #[test]
    fn test_restore_of_an_archive_with_a_garbled_trailer_needs_attention() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("broken.pack");
        craft_archive(&archive, |tar| {
            add_file(tar, "payload/a.txt", b"a");
            add_file(tar, "pack.trailer.toml", b"this is { not a trailer");
        });

        for dry_run in [true, false] {
            let dest = dir.path().join(format!("dest-{dry_run}"));
            let report = restore(&RestoreOptions {
                dry_run,
                ..RestoreOptions::new(&archive, &dest)
            })
            .expect("a garbled trailer does not stop a restore");
            assert!(
                report
                    .attention
                    .iter()
                    .any(|a| matches!(a, Attention::TrailerUnreadable { .. })),
                "dry_run = {dry_run}: {:?}",
                report.attention
            );
            assert_eq!(report.outcome(), Outcome::Attention, "dry_run = {dry_run}");
            assert!(report.needs_attention());
        }
        assert!(dir.path().join("dest-false/a.txt").is_file());
    }

    /// A path the pack dropped while it ran makes a restore of that archive need
    /// attention, on a real restore and on its prediction alike.
    #[test]
    fn test_restore_reports_what_the_trailer_says_was_dropped() {
        use crate::trailer::{DropCause, DroppedRecord};

        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path())
            .expect("canonicalize")
            .join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("b.txt"), "b");
        let out = dir.path().join("proj.pack");
        let opts = CreateOptions::new(&root, &out, "0.25.0");
        let scanned = crate::scan::scan_with(&root, &opts.rules).expect("scan");
        // The tree changes after the scan: `b.txt` is gone before it is read.
        fs::remove_file(root.join("b.txt")).expect("remove");
        let created = crate::create::create_from_scan(&opts, &root, &scanned).expect("create");
        assert_eq!(
            created.dropped_during_pack,
            vec![DroppedRecord {
                path: "b.txt".to_string(),
                cause: DropCause::Vanished,
            }]
        );

        for dry_run in [true, false] {
            let report = restore(&RestoreOptions {
                dry_run,
                ..RestoreOptions::new(&out, dir.path().join(format!("dest-{dry_run}")))
            })
            .expect("restore");
            assert!(report.needs_attention(), "dry_run = {dry_run}");
            assert!(
                report.attention.contains(&Attention::DroppedDuringPack {
                    path: "b.txt".to_string(),
                    cause: DropCause::Vanished,
                }),
                "dry_run = {dry_run}: {:?}",
                report.attention
            );
        }
    }

    // ------------------------------------------------------------------
    // partial restore
    // ------------------------------------------------------------------

    fn only(patterns: &[&str]) -> Selection {
        let owned: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
        Selection::only(&owned).expect("patterns compile")
    }

    /// Every file under `dest`, as sorted `/`-joined paths. Directories are not
    /// listed: parents of a selected file exist as a matter of course.
    fn files_under(dest: &Path) -> Vec<String> {
        let mut files: Vec<String> = walkdir::WalkDir::new(dest)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| !e.file_type().is_dir())
            .map(|e| rel_key(e.path().strip_prefix(dest).expect("under dest")))
            .collect();
        files.sort();
        files
    }

    /// A small project and its pack.
    fn small_project_pack(dir: &Path) -> PathBuf {
        let root = dir.join("proj");
        touch(&root.join("src/main.rs"), "fn main() {}");
        touch(&root.join("src/lib.rs"), "lib");
        touch(&root.join("src/util/mod.rs"), "m");
        touch(&root.join("docs/guide.md"), "g");
        touch(&root.join("README.md"), "r");
        let out = dir.join("proj.pack");
        pack(&root, &out);
        out
    }

    /// A file path selects that file; a directory selects its whole subtree and
    /// nothing that merely shares its prefix.
    #[test]
    fn test_selection_names_a_file_or_a_directory() {
        let file = only(&["src/main.rs"]);
        assert!(file.matches("src/main.rs"));
        assert!(!file.matches("src/lib.rs"));
        assert!(!file.matches("src"), "a file's parent is not selected");

        let dir = only(&["src"]);
        assert!(dir.matches("src"));
        assert!(dir.matches("src/main.rs"));
        assert!(dir.matches("src/util/mod.rs"));
        assert!(!dir.matches("srcs/a.rs"));
        assert!(!dir.matches("lib/src/a.rs"));

        // The shell's spelling of a directory selects the same thing.
        for spelled in ["src/", "./src", "./src/"] {
            let same = only(&[spelled]);
            assert!(same.matches("src/util/mod.rs"), "{spelled}");
            assert!(!same.matches("srcs"), "{spelled}");
        }
    }

    /// `*` stays inside one path component; `**` crosses them.
    #[test]
    fn test_selection_star_stays_in_a_component_and_double_star_crosses() {
        let star = only(&["src/*.rs"]);
        assert!(star.matches("src/a.rs"));
        assert!(!star.matches("src/x/b.rs"), "`*` must not cross a `/`");

        let double = only(&["src/**/*.rs"]);
        assert!(double.matches("src/a.rs"));
        assert!(double.matches("src/x/b.rs"));
        assert!(double.matches("src/x/y/c.rs"));
        assert!(!double.matches("src/x/b.txt"));

        // Any one of several patterns is enough.
        let several = only(&["README.md", "docs"]);
        assert!(several.matches("README.md"));
        assert!(several.matches("docs/guide.md"));
        assert!(!several.matches("src/a.rs"));
    }

    /// A broken glob is `BadPattern` naming it; no patterns at all is the whole
    /// archive, not an empty selection.
    #[test]
    fn test_selection_rejects_a_bad_glob_and_empty_means_all() {
        match Selection::only(&["ok".to_string(), "broken[".to_string()]) {
            Err(PackError::BadPattern { pattern, .. }) => assert_eq!(pattern, "broken["),
            other => panic!("expected BadPattern, got {other:?}"),
        }
        assert_eq!(Selection::only(&[]).expect("empty"), Selection::All);
        assert!(Selection::All.matches("anything/at/all"));
        assert!(Selection::All.patterns().is_empty());
        assert_eq!(only(&["a", "b"]).patterns(), ["a", "b"]);
    }

    /// A restore of part of a pack writes the selected entries and nothing else.
    #[test]
    fn test_partial_restore_writes_only_the_selected_entries() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_project_pack(dir.path());

        let dest = dir.path().join("out");
        let report = restore(&RestoreOptions {
            selection: only(&["src/main.rs", "docs"]),
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("restore");

        assert_eq!(files_under(&dest), ["docs/guide.md", "src/main.rs"]);
        assert_eq!(
            fs::read_to_string(dest.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
        assert_eq!(report.selection_patterns, ["src/main.rs", "docs"]);
        assert!(!report.dry_run);
        assert!(report.pointers_not_restored.is_empty());
    }

    /// The prediction names exactly the entries the real restore then writes.
    #[test]
    fn test_partial_dry_run_predicts_what_the_restore_writes() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_project_pack(dir.path());
        let selection = only(&["src/*.rs"]);

        let matched = crate::inspect::list_payload_paths(&archive)
            .expect("list")
            .into_iter()
            .filter(|p| selection.matches(p))
            .count() as u64;
        assert_eq!(matched, 2, "src/main.rs and src/lib.rs");

        let predicted = restore(&RestoreOptions {
            dry_run: true,
            selection: selection.clone(),
            ..RestoreOptions::new(&archive, dir.path().join("dry"))
        })
        .expect("dry run");
        assert!(predicted.dry_run);
        assert_eq!(predicted.entries_written, matched);
        assert_eq!(predicted.selection_patterns, ["src/*.rs"]);
        assert!(
            !dir.path().join("dry").exists(),
            "a dry run writes nothing, not even the destination"
        );

        let dest = dir.path().join("real");
        let real = restore(&RestoreOptions {
            selection,
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("restore");
        assert_eq!(real.entries_written, predicted.entries_written);
        assert_eq!(files_under(&dest), ["src/lib.rs", "src/main.rs"]);
    }

    /// Over an existing tree a partial restore replaces only what it carries and
    /// the rest staying is the point: `would_remain` is empty, and
    /// `would_overwrite` is limited to the selection.
    #[test]
    fn test_partial_dry_run_lists_only_selected_overwrites_and_no_remainders() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_project_pack(dir.path());
        let dest = dir.path().join("work");
        touch(&dest.join("src/main.rs"), "mine");
        touch(&dest.join("src/lib.rs"), "mine too");
        touch(&dest.join("notes.txt"), "not in the pack");

        let predicted = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["src/main.rs"]),
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("dry run");
        assert_eq!(predicted.would_overwrite, ["src/main.rs"]);
        assert!(predicted.would_remain.is_empty());
        assert!(
            !predicted
                .attention
                .iter()
                .any(|a| matches!(a, Attention::WouldRemain { .. })),
            "{:?}",
            predicted.attention
        );

        // Whole-archive behaviour is unchanged: the same prediction without a
        // selection still lists what survives.
        let whole = restore(&RestoreOptions {
            dry_run: true,
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("dry run");
        assert_eq!(whole.would_remain, ["notes.txt"]);
        assert!(whole.selection_patterns.is_empty());
    }

    /// A pattern that matches nothing refuses the restore before the
    /// destination exists, dry run or not, and names the pattern.
    #[test]
    fn test_unmatched_pattern_writes_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_project_pack(dir.path());

        for dry_run in [true, false] {
            let dest = dir.path().join(format!("never-{dry_run}"));
            let err = restore(&RestoreOptions {
                dry_run,
                // The first pattern matches; the second does not. The matching
                // one does not rescue the restore.
                selection: only(&["src/main.rs", "src/nope.rs"]),
                ..RestoreOptions::new(&archive, &dest)
            })
            .expect_err("a pattern with no match must refuse");
            match err {
                PackError::UnmatchedPatterns { patterns } => {
                    assert_eq!(patterns, ["src/nope.rs"], "dry_run = {dry_run}");
                }
                other => panic!("dry_run = {dry_run}: expected UnmatchedPatterns, got {other:?}"),
            }
            assert!(
                !dest.exists(),
                "dry_run = {dry_run}: nothing may be written, the destination included"
            );
        }

        // Over an existing destination (forced) nothing in it is touched either.
        let dest = dir.path().join("existing");
        touch(&dest.join("keep.txt"), "kept");
        let err = restore(&RestoreOptions {
            force: true,
            selection: only(&["missing"]),
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect_err("refuse");
        assert!(
            matches!(err, PackError::UnmatchedPatterns { .. }),
            "{err:?}"
        );
        assert_eq!(files_under(&dest), ["keep.txt"]);
    }

    /// A worktree built inside the project, wired the way git wires it.
    fn project_with_inner_worktree(root: &Path) {
        touch(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        touch(&root.join("top.txt"), "t");
        let wt = root.join(".worktrees/feature");
        touch(&wt.join("file.txt"), "work");
        let admin = root.join(".git/worktrees/feature");
        fs::create_dir_all(&admin).expect("mkdir");
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).expect("write");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .expect("write");
        fs::write(admin.join("commondir"), "../..\n").expect("write");
    }

    /// A pointer file the selection reaches is not written: it names the machine
    /// the pack came from, and a partial restore does not wire anything. It is
    /// listed instead, and is an attention item.
    #[test]
    fn test_partial_restore_does_not_write_worktree_pointer_files() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        project_with_inner_worktree(&root);
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        let selection = only(&[".git/worktrees/feature", ".worktrees/feature", "top.txt"]);
        let expected_pointers = [".git/worktrees/feature/gitdir", ".worktrees/feature/.git"];

        let predicted = restore(&RestoreOptions {
            dry_run: true,
            selection: selection.clone(),
            ..RestoreOptions::new(&archive, dir.path().join("dry"))
        })
        .expect("dry run");

        let dest = dir.path().join("out");
        let real = restore(&RestoreOptions {
            selection,
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("restore");

        assert_eq!(
            files_under(&dest),
            [
                ".git/worktrees/feature/commondir",
                ".worktrees/feature/file.txt",
                "top.txt"
            ],
            "the two pointer files are the only selected files left out"
        );
        for report in [&predicted, &real] {
            let mut listed = report.pointers_not_restored.clone();
            listed.sort();
            assert_eq!(listed, expected_pointers, "dry_run = {}", report.dry_run);
            for path in expected_pointers {
                assert!(
                    report.attention.contains(&Attention::PointerNotRestored {
                        path: path.to_string()
                    }),
                    "dry_run = {}: {path} missing from {:?}",
                    report.dry_run,
                    report.attention
                );
            }
            // Nothing was wired, so nothing is reported as wired or as missing.
            assert!(report.rewritten_worktrees.is_empty());
            assert!(report.missing_worktrees.is_empty());
            assert!(report.conflicting_worktrees.is_empty());
            assert!(report.needs_attention());
        }
        assert_eq!(predicted.entries_written, real.entries_written);

        // The same selection of a whole restore of the pack still wires them.
        let whole = restore(&RestoreOptions::new(&archive, dir.path().join("whole")))
            .expect("restore whole");
        assert_eq!(whole.rewritten_worktrees, ["feature"]);
        assert!(whole.pointers_not_restored.is_empty());
        assert!(whole.selection_patterns.is_empty());
    }

    /// When the root is itself a worktree its `.git` file is the pointer, and a
    /// selection that reaches it leaves it unwritten.
    #[test]
    fn test_partial_restore_does_not_write_the_root_git_file_of_a_worktree() {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("projects");
        let (_root, wt) = sibling_worktree(&src);
        let archive = dir.path().join("proj-feature.pack");
        pack(&wt, &archive);

        let dest = dir.path().join("out");
        let report = restore(&RestoreOptions {
            selection: only(&[".git", "work.txt"]),
            ..RestoreOptions::new(&archive, &dest)
        })
        .expect("restore");

        assert_eq!(files_under(&dest), ["work.txt"]);
        assert_eq!(report.pointers_not_restored, [".git"]);
        assert!(
            report.missing_worktree_parent.is_none(),
            "no wiring was tried"
        );
        assert!(
            report.attention.contains(&Attention::PointerNotRestored {
                path: ".git".to_string()
            }),
            "{:?}",
            report.attention
        );
    }

    /// A project with a secret in two directories; the pack leaves both behind.
    fn project_with_two_secrets(dir: &Path) -> PathBuf {
        let root = dir.join("proj");
        touch(&root.join("inside/app.toml"), "a");
        touch(&root.join("inside/.env"), "S=1");
        touch(&root.join("outside/app.toml"), "b");
        touch(&root.join("outside/.env"), "S=2");
        let out = dir.join("proj.pack");
        pack(&root, &out);
        out
    }

    /// The secrets a partial restore reports are the selected ones, in the list
    /// and in the attention items alike — one function decides, and the two
    /// cannot disagree.
    #[test]
    fn test_partial_restore_reports_only_the_selected_secrets() {
        let dir = TempDir::new().expect("tempdir");
        let archive = project_with_two_secrets(dir.path());

        let whole = restore(&RestoreOptions::new(&archive, dir.path().join("whole")))
            .expect("restore whole");
        let mut all: Vec<&str> = whole
            .secrets_not_carried
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        all.sort();
        assert_eq!(all, ["inside/.env", "outside/.env"], "both are recorded");

        for dry_run in [true, false] {
            let report = restore(&RestoreOptions {
                dry_run,
                selection: only(&["inside"]),
                ..RestoreOptions::new(&archive, dir.path().join(format!("part-{dry_run}")))
            })
            .expect("restore");

            let listed: Vec<String> = report
                .secrets_not_carried
                .iter()
                .map(|s| s.path.clone())
                .collect();
            let items: Vec<String> = report
                .attention
                .iter()
                .filter_map(|a| match a {
                    Attention::SecretNotCarried { path } => Some(path.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(listed, ["inside/.env"], "dry_run = {dry_run}");
            assert_eq!(items, listed, "dry_run = {dry_run}: list and items agree");
            assert!(report.needs_attention());

            // `of_record` asked directly gives the same answer as the report.
            let record = PackRecord {
                head: report.manifest.clone(),
                trailer: TrailerState::Absent,
            };
            let selection = only(&["inside"]);
            let direct: Vec<String> = attention::of_record(&record, Operation::Restore(&selection))
                .into_iter()
                .filter_map(|a| match a {
                    Attention::SecretNotCarried { path } => Some(path),
                    _ => None,
                })
                .collect();
            assert_eq!(direct, listed, "dry_run = {dry_run}");
        }

        // A selection that reaches no secret raises no secret item.
        let none = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["inside/app.toml"]),
            ..RestoreOptions::new(&archive, dir.path().join("none"))
        })
        .expect("dry run");
        assert!(none.secrets_not_carried.is_empty());
        assert!(none.attention.is_empty(), "{:?}", none.attention);
        assert!(!none.needs_attention());
    }

    /// A dropped cache is reported when the selection names it or something
    /// inside it, and not otherwise.
    #[test]
    fn test_partial_restore_reports_only_the_selected_caches() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("node_modules/pkg/x"), "bin");
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        let caches = |pattern: &str| -> Vec<String> {
            restore(&RestoreOptions {
                dry_run: true,
                selection: only(&[pattern]),
                ..RestoreOptions::new(&archive, dir.path().join("d"))
            })
            .expect("dry run")
            .regenerable_caches
            .into_iter()
            .map(|c| c.path)
            .collect()
        };
        assert!(caches("a.txt").is_empty(), "a selection of one file");
        assert_eq!(caches("*"), ["node_modules"], "a pattern that names it");
        assert_eq!(
            caches("**/a.txt"),
            ["node_modules"],
            "a pattern that may reach in"
        );
        assert_eq!(caches("**"), ["node_modules"]);

        // A path inside the dropped cache is something the archive knows about:
        // not an error, nothing to write, and the cache is listed.
        assert_eq!(caches("node_modules/pkg/x"), ["node_modules"]);

        // A path nowhere in the archive is still refused.
        let refused = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["node_modules2/pkg/x"]),
            ..RestoreOptions::new(&archive, dir.path().join("d"))
        });
        assert!(
            matches!(refused, Err(PackError::UnmatchedPatterns { .. })),
            "{refused:?}"
        );
    }

    /// A mistyped `**/…` pattern is refused even when the pack dropped a cache:
    /// reaching a cache only through a leading `**` is not "the archive knows
    /// about it", or every such typo would succeed and write nothing.
    #[test]
    fn test_globstar_typo_is_refused_despite_a_dropped_cache() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("node_modules/pkg/x"), "bin");
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        for dry_run in [true, false] {
            let dest = dir.path().join(format!("d-{dry_run}"));
            let refused = restore(&RestoreOptions {
                dry_run,
                selection: only(&["**/a.txtt"]),
                ..RestoreOptions::new(&archive, &dest)
            });
            assert!(
                matches!(refused, Err(PackError::UnmatchedPatterns { .. })),
                "dry_run = {dry_run}: {refused:?}"
            );
            assert!(!dest.exists(), "dry_run = {dry_run}");
        }
    }

    /// Asking for a secret the pack deliberately did not carry is not "no such
    /// path": the restore succeeds, writes nothing for it, and reports the secret
    /// the way any restore does. A pattern that matches nothing at all is still
    /// refused.
    #[test]
    fn test_restoring_only_a_recorded_secret_is_reported_not_refused() {
        let dir = TempDir::new().expect("tempdir");
        let archive = project_with_two_secrets(dir.path());

        for dry_run in [true, false] {
            let dest = dir.path().join(format!("out-{dry_run}"));
            let report = restore(&RestoreOptions {
                dry_run,
                selection: only(&["inside/.env"]),
                ..RestoreOptions::new(&archive, &dest)
            })
            .unwrap_or_else(|e| panic!("dry_run = {dry_run}: {e:?}"));

            assert_eq!(report.entries_written, 0, "dry_run = {dry_run}");
            if !dry_run {
                assert!(files_under(&dest).is_empty(), "nothing was written");
            }
            let listed: Vec<&str> = report
                .secrets_not_carried
                .iter()
                .map(|s| s.path.as_str())
                .collect();
            assert_eq!(listed, ["inside/.env"], "dry_run = {dry_run}");
            assert!(
                report.attention.contains(&Attention::SecretNotCarried {
                    path: "inside/.env".to_string()
                }),
                "dry_run = {dry_run}: {:?}",
                report.attention
            );
            assert_eq!(report.outcome(), Outcome::Attention, "dry_run = {dry_run}");
        }

        // Beside a real match, a pattern matching nothing is still the error,
        // and it is the only one named.
        let err = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["inside/.env", "inside/app.toml", "inside/nothing"]),
            ..RestoreOptions::new(&archive, dir.path().join("never"))
        })
        .expect_err("refuse");
        match err {
            PackError::UnmatchedPatterns { patterns } => {
                assert_eq!(patterns, ["inside/nothing"]);
            }
            other => panic!("expected UnmatchedPatterns, got {other:?}"),
        }
        assert!(!dir.path().join("never").exists());
    }

    /// The same for a path the trailer says was lost while packing.
    #[test]
    fn test_restoring_only_a_dropped_path_is_reported_not_refused() {
        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path())
            .expect("canonicalize")
            .join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("gone.txt"), "g");
        let out = dir.path().join("proj.pack");
        let opts = CreateOptions::new(&root, &out, "0.25.0");
        let scanned = crate::scan::scan_with(&root, &opts.rules).expect("scan");
        fs::remove_file(root.join("gone.txt")).expect("remove");
        crate::create::create_from_scan(&opts, &root, &scanned).expect("create");

        let report = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["gone.txt"]),
            ..RestoreOptions::new(&out, dir.path().join("d"))
        })
        .expect("a recorded dropped path is not unmatched");
        assert_eq!(report.entries_written, 0);
        assert!(
            report.attention.iter().any(
                |a| matches!(a, Attention::DroppedDuringPack { path, .. } if path == "gone.txt")
            ),
            "{:?}",
            report.attention
        );
    }

    /// Whether a pattern reaches *inside* a directory that is not in the
    /// payload, which is how a dropped cache is selected.
    #[test]
    fn test_selection_reaches_inside_a_directory() {
        // (pattern, reaches `node_modules` as a report reads it, reaches it by
        // name)
        for (pattern, through_globstar, named) in [
            ("node_modules", true, true),
            ("node_modules/pkg/x", true, true),
            ("node_modules/*/x", true, true),
            ("**/x", true, false),
            ("node_modules/**", true, true),
            ("n*", true, true),
            ("src", false, false),
            ("src/node_modules", false, false),
            ("node_modules2/x", false, false),
            ("a/b/c", false, false),
        ] {
            let selection = only(&[pattern]);
            assert_eq!(
                selection.selects_cache("node_modules", Reach::ThroughGlobstar),
                through_globstar,
                "{pattern} through a `**`"
            );
            assert_eq!(
                selection.selects_cache("node_modules", Reach::Named),
                named,
                "{pattern} by name"
            );
        }
        assert!(only(&["a/b/c"]).selects_cache("a/b", Reach::Named));
        assert!(!only(&["a/b/c"]).selects_cache("a/x", Reach::Named));
        assert!(Selection::All.selects_cache("anything", Reach::Named));
    }

    /// A pattern that reaches a dropped cache only through a leading `**` does
    /// not make the selection "known": it matches nothing the archive says, and
    /// is refused, while the report would still list the cache for a selection
    /// that is otherwise valid.
    #[test]
    fn test_a_leading_globstar_does_not_make_a_pattern_known_through_a_cache() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a.txt"), "a");
        touch(&root.join("node_modules/pkg/x"), "bin");
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        let err = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["**/nope.rs"]),
            ..RestoreOptions::new(&archive, dir.path().join("d"))
        })
        .expect_err("`**/nope.rs` names nothing");
        assert!(
            matches!(err, PackError::UnmatchedPatterns { .. }),
            "{err:?}"
        );
    }

    /// A partial dry run and the real restore of the same selection build the
    /// same set: the same `entries_written`, the same files on disk as the
    /// prediction names, the same symlink, hard link and pointer lists.
    #[test]
    fn test_partial_dry_run_and_restore_choose_the_same_set() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        project_with_inner_worktree(&root);
        touch(&root.join("src/main.rs"), "m");
        touch(&root.join("src/util/mod.rs"), "u");
        touch(&root.join("src/util/deep/x.rs"), "x");
        touch(&root.join("docs/guide.md"), "g");
        touch(&root.join("other/keep.txt"), "k");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent/lds-a", root.join("src/link"))
                .expect("symlink");
            std::os::unix::fs::symlink("/nonexistent/lds-b", root.join("other/link"))
                .expect("symlink");
        }
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        let entry_dirs = real_entry_dirs(&archive);
        let pointer_files = [".git/worktrees/feature/gitdir", ".worktrees/feature/.git"];
        for (n, patterns) in [
            vec!["src"],
            vec!["src/**/*.rs", "docs"],
            vec!["src/*.rs", ".worktrees/feature", ".git/worktrees/feature"],
            vec!["top.txt", "other/keep.txt"],
        ]
        .into_iter()
        .enumerate()
        {
            let label = format!("{patterns:?}");
            let selection = only(&patterns);

            let predicted = restore(&RestoreOptions {
                dry_run: true,
                selection: selection.clone(),
                ..RestoreOptions::new(&archive, dir.path().join("dry"))
            })
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));

            let dest = dir.path().join(format!("real-{n}"));
            let real = restore(&RestoreOptions {
                selection: selection.clone(),
                ..RestoreOptions::new(&archive, &dest)
            })
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));

            assert_eq!(predicted.entries_written, real.entries_written, "{label}");
            assert_eq!(
                predicted.pointers_not_restored, real.pointers_not_restored,
                "{label}"
            );
            let paths = |r: &RestoreReport| -> Vec<String> {
                r.dangling_symlinks.iter().map(|s| s.path.clone()).collect()
            };
            assert_eq!(paths(&predicted), paths(&real), "{label}");
            assert_eq!(
                predicted.hard_links_not_created.len(),
                real.hard_links_not_created.len(),
                "{label}"
            );

            // What the selection should take, worked out from the payload list:
            // the files and links on disk are exactly those, less the pointer
            // files, and the prediction counts them plus the directories chosen.
            let listed = crate::inspect::list_payload_paths(&archive).expect("list");
            let chosen: Vec<&String> = listed.iter().filter(|p| selection.matches(p)).collect();
            let mut expected_files: Vec<String> = chosen
                .iter()
                .filter(|p| !entry_dirs.contains(p.as_str()))
                .filter(|p| !pointer_files.contains(&p.as_str()))
                .map(|p| p.to_string())
                .collect();
            expected_files.sort();
            assert_eq!(files_under(&dest), expected_files, "{label}");
            let chosen_dirs = chosen
                .iter()
                .filter(|p| entry_dirs.contains(p.as_str()))
                .count();
            assert_eq!(
                predicted.entries_written,
                (expected_files.len() + chosen_dirs) as u64,
                "{label}"
            );
            assert!(!expected_files.is_empty(), "{label}: a non-trivial case");
        }
    }

    /// The directories the archive lists as entries of their own.
    fn real_entry_dirs(archive: &Path) -> BTreeSet<String> {
        let file = File::open(archive).expect("open");
        let mut tar = tar::Archive::new(zstd::stream::Decoder::new(file).expect("zstd"));
        tar.entries()
            .expect("entries")
            .filter_map(|e| e.ok())
            .filter(|e| e.header().entry_type() == tar::EntryType::Directory)
            .filter_map(|e| {
                let path = e.path().ok()?.to_path_buf();
                let rel = path.strip_prefix(PAYLOAD_PREFIX).ok()?.to_path_buf();
                Some(rel_key(&rel))
            })
            .collect()
    }

    /// Dangling links are checked for the selected links only.
    #[cfg(unix)]
    #[test]
    fn test_partial_restore_checks_only_the_selected_symlinks() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        touch(&root.join("a/file.txt"), "a");
        touch(&root.join("b/file.txt"), "b");
        std::os::unix::fs::symlink("/nonexistent/lds-target-a", root.join("a/link"))
            .expect("symlink");
        std::os::unix::fs::symlink("/nonexistent/lds-target-b", root.join("b/link"))
            .expect("symlink");
        let archive = dir.path().join("proj.pack");
        pack(&root, &archive);

        for dry_run in [true, false] {
            let report = restore(&RestoreOptions {
                dry_run,
                selection: only(&["b"]),
                ..RestoreOptions::new(&archive, dir.path().join(format!("out-{dry_run}")))
            })
            .expect("restore");
            let links: Vec<&str> = report
                .dangling_symlinks
                .iter()
                .map(|s| s.path.as_str())
                .collect();
            assert_eq!(links, ["b/link"], "dry_run = {dry_run}");
        }

        // A relative link whose target is in the pack but not selected will
        // dangle, and the prediction says so.
        let rel_root = dir.path().join("rel");
        touch(&rel_root.join("target.txt"), "t");
        std::os::unix::fs::symlink("target.txt", rel_root.join("link")).expect("symlink");
        let rel_archive = dir.path().join("rel.pack");
        pack(&rel_root, &rel_archive);
        let predicted = restore(&RestoreOptions {
            dry_run: true,
            selection: only(&["link"]),
            ..RestoreOptions::new(&rel_archive, dir.path().join("rel-out"))
        })
        .expect("dry run");
        assert_eq!(predicted.dangling_symlinks.len(), 1);
        let real = restore(&RestoreOptions {
            selection: only(&["link"]),
            ..RestoreOptions::new(&rel_archive, dir.path().join("rel-real"))
        })
        .expect("restore");
        assert_eq!(real.dangling_symlinks.len(), 1, "and so does the restore");
    }

    /// Hard links are reported for the selected ones only.
    #[cfg(unix)]
    #[test]
    fn test_partial_restore_reports_only_the_selected_hard_links() {
        let dir = TempDir::new().expect("tempdir");
        let archive = dir.path().join("linky.pack");
        craft_archive(&archive, |tar| {
            add_file(tar, "payload/keep.txt", b"k");
            for name in ["payload/a/link", "payload/b/link"] {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_link(&mut h, name, "/somewhere/else")
                    .expect("hard link entry");
            }
        });

        for dry_run in [true, false] {
            let report = restore(&RestoreOptions {
                dry_run,
                selection: only(&["a", "keep.txt"]),
                ..RestoreOptions::new(&archive, dir.path().join(format!("out-{dry_run}")))
            })
            .expect("restore");
            let links: Vec<&str> = report
                .hard_links_not_created
                .iter()
                .map(|h| h.path.as_str())
                .collect();
            assert_eq!(links, ["a/link"], "dry_run = {dry_run}");
            assert_eq!(report.entries_written, 1, "dry_run = {dry_run}");
        }
    }

    /// What the trailer says was lost is reported for the selected paths only.
    #[test]
    fn test_partial_restore_reports_only_the_selected_trailer_items() {
        use crate::trailer::DropCause;

        let dir = TempDir::new().expect("tempdir");
        let root = fs::canonicalize(dir.path())
            .expect("canonicalize")
            .join("proj");
        touch(&root.join("d/a.txt"), "a");
        touch(&root.join("d/b.txt"), "b");
        touch(&root.join("e/c.txt"), "c");
        touch(&root.join("e/d.txt"), "d");
        let out = dir.path().join("proj.pack");
        let opts = CreateOptions::new(&root, &out, "0.25.0");
        let scanned = crate::scan::scan_with(&root, &opts.rules).expect("scan");
        fs::remove_file(root.join("d/b.txt")).expect("remove");
        fs::remove_file(root.join("e/d.txt")).expect("remove");
        crate::create::create_from_scan(&opts, &root, &scanned).expect("create");

        let dropped = |patterns: &[&str]| -> Vec<String> {
            restore(&RestoreOptions {
                dry_run: true,
                selection: only(patterns),
                ..RestoreOptions::new(&out, dir.path().join("d"))
            })
            .expect("dry run")
            .attention
            .into_iter()
            .filter_map(|a| match a {
                Attention::DroppedDuringPack { path, cause } => {
                    assert_eq!(cause, DropCause::Vanished);
                    Some(path)
                }
                _ => None,
            })
            .collect()
        };
        assert_eq!(dropped(&["d"]), ["d/b.txt"]);
        assert_eq!(dropped(&["e/c.txt"]), Vec::<String>::new());
        assert_eq!(dropped(&["d", "e"]), ["d/b.txt", "e/d.txt"]);
    }
}

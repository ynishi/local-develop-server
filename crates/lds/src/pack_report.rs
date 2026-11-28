//! What the bin hands to callers about a pack, as typed output.
//!
//! The pack crate's report types are domain values: they carry no serde and no
//! schema, so what a caller sees is not tied to how the library names its
//! internals. This module owns the outward shape instead. The types here are
//! the single source of truth for the field list — the MCP tool returns them
//! through rmcp's `Json<T>`, so the tool's `outputSchema` is generated from
//! them and a hand-written description of keys cannot drift from what is sent.

use lds_core::config::Config;
use lds_pack::{
    Attention, CacheRecord, ChangeKind, ChangedRecord, CreateReport, DigestAlgorithm, DropCause,
    DroppedRecord, HardLinkRecord, InspectReport, IntegrityProblem, KeptOverSecret, RestoreReport,
    RuleOverrides, SkipRecord, SpecialKind, SpecialRecord, Stats, SymlinkRecord, TrailerState,
    UnverifiableReason, VerifyOutcome, VerifyReport, WorktreeConflict, WorktreeOrigin,
    WorktreeRecord,
};
use schemars::JsonSchema;
use serde::Serialize;

/// The `[pack]` section of the config, as the rule overrides the pack crate takes.
///
/// The one place this mapping is written: the CLI and the MCP tools both build
/// their rules from it, so a rule added to `[pack]` reaches both or neither.
pub fn overrides_from_config(config: &Config) -> RuleOverrides {
    RuleOverrides {
        secret_globs: config.pack.secret_globs.clone(),
        cache_dirs: config.pack.cache_dirs.clone(),
        keep: config.pack.keep.clone(),
        no_link_report: config.pack.no_link_report.clone(),
    }
}

// ---------------------------------------------------------------------------
// Nested output types
//
// Each mirrors one record of the pack crate, field for field, with the names
// and value shapes the MCP tools have always returned. They are owned here so
// the pack crate needs neither serde output nor a schema, and so what a caller
// sees is not whatever the library happens to name its internals.
// ---------------------------------------------------------------------------

/// Aggregate payload counts.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StatsOutput {
    /// Regular files.
    pub file_count: u64,
    /// Symlinks, stored as links.
    pub symlink_count: u64,
    /// Sum of regular-file sizes in bytes, before compression.
    pub total_bytes: u64,
}

impl From<&Stats> for StatsOutput {
    fn from(s: &Stats) -> Self {
        Self {
            file_count: s.file_count,
            symlink_count: s.symlink_count,
            total_bytes: s.total_bytes,
        }
    }
}

/// The four rule lists given for one run (the command line).
#[derive(Debug, Serialize, JsonSchema)]
pub struct RuleSetOutput {
    /// Extra secret globs.
    pub secret_globs: Vec<String>,
    /// Extra cache directory globs.
    pub cache_dirs: Vec<String>,
    /// Globs packed despite matching a secret or cache rule.
    pub keep: Vec<String>,
    /// Globs whose symlinks were left out of the link report.
    pub no_link_report: Vec<String>,
}

impl From<&lds_pack::RuleSet> for RuleSetOutput {
    fn from(r: &lds_pack::RuleSet) -> Self {
        Self {
            secret_globs: r.secret_globs.clone(),
            cache_dirs: r.cache_dirs.clone(),
            keep: r.keep.clone(),
            no_link_report: r.no_link_report.clone(),
        }
    }
}

/// A path that was left out, with the reason.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SkipOutput {
    /// Path relative to the project root.
    pub path: String,
    /// The pattern or rule that skipped it.
    pub reason: String,
}

impl From<&SkipRecord> for SkipOutput {
    fn from(s: &SkipRecord) -> Self {
        Self {
            path: s.path.clone(),
            reason: s.reason.clone(),
        }
    }
}

/// A cache directory that was dropped, and the size of what went with it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CacheOutput {
    /// Path relative to the project root.
    pub path: String,
    /// Which rule named it a cache.
    pub reason: String,
    /// Regular files below it that were not packed.
    pub file_count: u64,
    /// Sum of those files' sizes in bytes.
    pub total_bytes: u64,
    /// Credential-looking files found inside it.
    pub secrets: Vec<SkipOutput>,
}

impl From<&CacheRecord> for CacheOutput {
    fn from(c: &CacheRecord) -> Self {
        Self {
            path: c.path.clone(),
            reason: c.reason.clone(),
            file_count: c.file_count,
            total_bytes: c.total_bytes,
            secrets: c.secrets.iter().map(SkipOutput::from).collect(),
        }
    }
}

/// A symlink, recorded verbatim.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SymlinkOutput {
    /// Path of the link, relative to the project root.
    pub path: String,
    /// The raw link target.
    pub target: String,
    /// Whether the target resolves outside the project root.
    pub outside_root: bool,
}

impl From<&SymlinkRecord> for SymlinkOutput {
    fn from(s: &SymlinkRecord) -> Self {
        Self {
            path: s.path.clone(),
            target: s.target.clone(),
            outside_root: s.outside_root,
        }
    }
}

/// A registered git worktree.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WorktreeOutput {
    /// Worktree name (the directory under `.git/worktrees/`).
    pub name: String,
    /// Location relative to the project root; null when it lives outside the
    /// root and its contents are not in the pack.
    pub path: Option<String>,
    /// Absolute path of the worktree when the pack was made.
    pub source_path: String,
    /// Whether the worktree's contents are in the payload.
    pub included: bool,
}

impl From<&WorktreeRecord> for WorktreeOutput {
    fn from(w: &WorktreeRecord) -> Self {
        Self {
            name: w.name.clone(),
            path: w.path.clone(),
            source_path: w.source_path.clone(),
            included: w.included,
        }
    }
}

/// The repository a packed worktree checkout belongs to.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WorktreeOriginOutput {
    /// This worktree's name under the parent's `.git/worktrees/`.
    pub name: String,
    /// Absolute path of the parent's admin directory, as of pack time.
    pub admin_path: String,
    /// Absolute path of the parent repository root, as of pack time.
    pub parent_root: String,
}

impl From<&WorktreeOrigin> for WorktreeOriginOutput {
    fn from(o: &WorktreeOrigin) -> Self {
        Self {
            name: o.name.clone(),
            admin_path: o.admin_path.clone(),
            parent_root: o.parent_root.clone(),
        }
    }
}

/// A file a `keep` rule carried past a secret rule.
#[derive(Debug, Serialize, JsonSchema)]
pub struct KeptOverSecretOutput {
    /// Path relative to the project root.
    pub path: String,
    /// The `keep` glob that rescued it.
    pub keep_pattern: String,
    /// The secret glob that would otherwise have excluded it.
    pub secret_pattern: String,
}

impl From<&KeptOverSecret> for KeptOverSecretOutput {
    fn from(k: &KeptOverSecret) -> Self {
        Self {
            path: k.path.clone(),
            keep_pattern: k.keep_pattern.clone(),
            secret_pattern: k.secret_pattern.clone(),
        }
    }
}

/// What kind of non-regular file a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpecialKindOutput {
    /// A unix domain socket.
    Socket,
    /// A named pipe.
    Fifo,
    /// A character device.
    CharDevice,
    /// A block device.
    BlockDevice,
    /// Something else, or not nameable on this platform.
    Unknown,
}

impl From<SpecialKind> for SpecialKindOutput {
    fn from(kind: SpecialKind) -> Self {
        match kind {
            SpecialKind::Socket => Self::Socket,
            SpecialKind::Fifo => Self::Fifo,
            SpecialKind::CharDevice => Self::CharDevice,
            SpecialKind::BlockDevice => Self::BlockDevice,
            SpecialKind::Unknown => Self::Unknown,
        }
    }
}

/// A socket, fifo or device that was not packed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SpecialOutput {
    /// Path relative to the project root.
    pub path: String,
    /// What the path is.
    pub kind: SpecialKindOutput,
}

impl From<&SpecialRecord> for SpecialOutput {
    fn from(s: &SpecialRecord) -> Self {
        Self {
            path: s.path.clone(),
            kind: s.kind.into(),
        }
    }
}

/// What the write found in place of a path the scan meant to pack, tagged by
/// `cause`.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum DropCauseOutput {
    /// The path no longer exists.
    Vanished,
    /// The path is now a socket, fifo or device.
    BecameSpecial {
        /// What it is now.
        kind: SpecialKindOutput,
    },
    /// The path is now a symlink.
    BecameSymlink,
    /// The path is now a directory.
    BecameDir,
    /// The path is now a regular file, where a directory or symlink was seen.
    BecameFile,
    /// A directory on the way to the path stopped being a directory.
    AncestorNotADirectory {
        /// The first such component, relative to the project root.
        ancestor: String,
    },
    /// A cause this lds has no name for.
    Other,
}

impl From<&DropCause> for DropCauseOutput {
    fn from(cause: &DropCause) -> Self {
        match cause {
            DropCause::Vanished => Self::Vanished,
            DropCause::BecameSpecial { kind } => Self::BecameSpecial {
                kind: (*kind).into(),
            },
            DropCause::BecameSymlink => Self::BecameSymlink,
            DropCause::BecameDir => Self::BecameDir,
            DropCause::BecameFile => Self::BecameFile,
            DropCause::AncestorNotADirectory { ancestor } => Self::AncestorNotADirectory {
                ancestor: ancestor.clone(),
            },
            // A cause added after this was written has no name here yet.
            _ => Self::Other,
        }
    }
}

/// One way a file changed while it was being packed, tagged by `change`.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum ChangeOutput {
    /// The file opened is not the one the scan listed: another file was put at
    /// the path after the scan, and the new one was packed.
    ReplacedSinceScan,
    /// The file ended before the size it had when it was opened; the rest of the
    /// entry is zeroes.
    Shrank {
        /// Bytes of zero padding in the archive.
        padded_bytes: u64,
    },
    /// The file had more than the size it had when it was opened; what was added
    /// is not in the archive.
    Grew {
        /// Bytes left out; a lower bound (any growth reads as 1).
        truncated_bytes: u64,
    },
    /// The file's modification time moved while it was read,
    /// without it ending short or running long.
    Modified,
    /// When the read was done the path named a different file than the one that
    /// was read; the content is the opened file's.
    Replaced,
    /// A second look at the file after it was read could not be made, so
    /// nothing is known about what it would have shown.
    NotRechecked {
        /// What could not be looked at, and why.
        detail: String,
    },
    /// A change this lds has no name for.
    Other,
}

impl From<&ChangeKind> for ChangeOutput {
    fn from(change: &ChangeKind) -> Self {
        match change {
            ChangeKind::ReplacedSinceScan => Self::ReplacedSinceScan,
            ChangeKind::Shrank { padded_bytes } => Self::Shrank {
                padded_bytes: *padded_bytes,
            },
            ChangeKind::Grew { truncated_bytes } => Self::Grew {
                truncated_bytes: *truncated_bytes,
            },
            ChangeKind::Modified => Self::Modified,
            ChangeKind::Replaced => Self::Replaced,
            ChangeKind::NotRechecked { detail } => Self::NotRechecked {
                detail: detail.clone(),
            },
            // A change added after this was written has no name here yet.
            _ => Self::Other,
        }
    }
}

/// The changes of one file, in the order the pack crate lists them.
fn change_outputs(changes: &[ChangeKind]) -> Vec<ChangeOutput> {
    changes.iter().map(ChangeOutput::from).collect()
}

/// A file that is in the payload but changed while it was being packed.
///
/// What was read of it may not be a consistent view of the file; the run was not
/// stopped and the archive verifies.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChangedOutput {
    /// Path relative to the project root.
    pub path: String,
    /// Every change found, tagged by `change`.
    pub changes: Vec<ChangeOutput>,
}

impl From<&ChangedRecord> for ChangedOutput {
    fn from(c: &ChangedRecord) -> Self {
        Self {
            path: c.path.clone(),
            changes: change_outputs(&c.changes),
        }
    }
}

/// A path the scan meant to pack that did not make it into the payload.
///
/// The cause is flattened into the record, as the archive's trailer has it:
/// `{"path": "a/x", "cause": "vanished"}`, with `kind` or `ancestor` beside it
/// for the causes that carry one.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DropOutput {
    /// Path relative to the project root.
    pub path: String,
    /// What the write found in its place.
    #[serde(flatten)]
    pub cause: DropCauseOutput,
}

impl From<&DroppedRecord> for DropOutput {
    fn from(d: &DroppedRecord) -> Self {
        Self {
            path: d.path.clone(),
            cause: (&d.cause).into(),
        }
    }
}

/// A worktree pairing that was left unwired.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WorktreeConflictOutput {
    /// Worktree name under `.git/worktrees/`.
    pub name: String,
    /// The occupied path the wiring stopped at.
    pub path: String,
    /// What was found there.
    pub found: String,
}

impl From<&WorktreeConflict> for WorktreeConflictOutput {
    fn from(c: &WorktreeConflict) -> Self {
        Self {
            name: c.name.clone(),
            path: c.path.clone(),
            found: c.found.clone(),
        }
    }
}

/// A hard link the archive carried and the restore did not create.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HardLinkOutput {
    /// Path of the link, relative to the restored root.
    pub path: String,
    /// The target as the archive wrote it.
    pub target: String,
    /// A command that would create the link, for the operator to run once they
    /// have looked at the target.
    pub command: String,
}

impl From<&HardLinkRecord> for HardLinkOutput {
    fn from(h: &HardLinkRecord) -> Self {
        Self {
            path: h.path.clone(),
            target: h.target.clone(),
            command: h.command.clone(),
        }
    }
}

/// One thing to look at after an operation; `kind` says which.
///
/// The same list appears on every operation's output as `attention`.
/// `needs_attention` is true when it is not empty, and also for a failed
/// verification, which needs someone to look whether or not it lists anything.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionOutput {
    /// A secret-looking file was not packed; move it yourself.
    SecretNotCarried {
        /// Path relative to the project root.
        path: String,
    },
    /// A credential was inside a dropped cache and went with it.
    SecretInCache {
        /// The cache directory.
        cache: String,
        /// Path of the credential.
        path: String,
    },
    /// A symlink points outside the project and can dangle after a restore
    /// elsewhere.
    OutsideSymlink {
        /// Path of the link.
        path: String,
        /// The link target.
        target: String,
    },
    /// A worktree's checkout is beside the project and travels in its own pack.
    WorktreePackedSeparately {
        /// Worktree name.
        name: String,
        /// Where the checkout was when the pack was made.
        source_path: String,
    },
    /// This pack is a worktree checkout; its repository travels in another pack.
    IsWorktree {
        /// Where the repository was when the pack was made.
        parent_root: String,
    },
    /// A file is in the payload but changed while it was being packed. Not
    /// raised for a file whose only change is `replaced_since_scan` (an editor's
    /// save): that is listed in `changed_during_pack` but needs nothing.
    ChangedDuringPack {
        /// Path relative to the project root.
        path: String,
        /// Every change found, each tagged by its own `change`.
        changes: Vec<ChangeOutput>,
    },
    /// A path the scan meant to pack is not in the payload.
    ///
    /// The cause is the same typed value `dropped_during_pack` uses, nested
    /// under `cause` rather than flattened in: flattened, its own `kind` field
    /// (for `became_special`) would collide with this enum's `kind` tag.
    DroppedDuringPack {
        /// Path relative to the project root.
        path: String,
        /// What the write found in its place, tagged by its own `cause`.
        cause: DropCauseOutput,
    },
    /// The archive's trailer is there but cannot be understood, so what it says
    /// about paths lost while packing is unknown.
    TrailerUnreadable {
        /// Why, in the reader's words.
        detail: String,
    },
    /// The archive could not be checked: neither a pass nor a failure.
    Unverifiable {
        /// Why nothing could be checked.
        reason: UnverifiableReasonOutput,
    },
    /// An item a newer pack crate reports that this lds has no name for. Still
    /// something to look at; `description` says what, in the library's words.
    Other {
        /// The item, described.
        description: String,
    },
    /// A restored symlink whose target does not exist here.
    DanglingSymlink {
        /// Path of the link, relative to the restored root.
        path: String,
        /// The link target.
        target: String,
    },
    /// A worktree whose checkout is not on this machine.
    MissingWorktree {
        /// Worktree name.
        name: String,
    },
    /// A worktree pairing left unwired: the counterpart's place is occupied.
    ConflictingWorktree {
        /// Worktree name.
        name: String,
        /// The occupied path.
        path: String,
        /// What was found there.
        found: String,
    },
    /// This pack is a worktree and its repository is not beside it here.
    MissingWorktreeParent {
        /// Where the repository was when the pack was made.
        parent_root: String,
    },
    /// Dry run: an existing file the restore would replace.
    WouldOverwrite {
        /// Path relative to the destination.
        path: String,
    },
    /// Dry run: an existing file the pack does not carry, which would survive.
    WouldRemain {
        /// Path relative to the destination.
        path: String,
    },
    /// A hard link the archive carried and the restore did not create.
    HardLinkNotCreated {
        /// Path of the link.
        path: String,
        /// The target as the archive wrote it.
        target: String,
        /// A command that would create the link.
        command: String,
    },
    /// A worktree pointer file a partial restore was asked for and did not
    /// write: it names paths on the machine the pack came from.
    PointerNotRestored {
        /// Path relative to the restored root.
        path: String,
    },
}

impl From<&Attention> for AttentionOutput {
    fn from(item: &Attention) -> Self {
        match item {
            Attention::SecretNotCarried { path } => Self::SecretNotCarried { path: path.clone() },
            Attention::SecretInCache { cache, path } => Self::SecretInCache {
                cache: cache.clone(),
                path: path.clone(),
            },
            Attention::OutsideSymlink { path, target } => Self::OutsideSymlink {
                path: path.clone(),
                target: target.clone(),
            },
            Attention::WorktreePackedSeparately { name, source_path } => {
                Self::WorktreePackedSeparately {
                    name: name.clone(),
                    source_path: source_path.clone(),
                }
            }
            Attention::IsWorktree { parent_root } => Self::IsWorktree {
                parent_root: parent_root.clone(),
            },
            Attention::ChangedDuringPack { path, changes } => Self::ChangedDuringPack {
                path: path.clone(),
                changes: change_outputs(changes),
            },
            Attention::DroppedDuringPack { path, cause } => Self::DroppedDuringPack {
                path: path.clone(),
                cause: cause.into(),
            },
            Attention::Unverifiable { reason } => Self::Unverifiable {
                reason: (*reason).into(),
            },
            Attention::DanglingSymlink { path, target } => Self::DanglingSymlink {
                path: path.clone(),
                target: target.clone(),
            },
            Attention::MissingWorktree { name } => Self::MissingWorktree { name: name.clone() },
            Attention::ConflictingWorktree { name, path, found } => Self::ConflictingWorktree {
                name: name.clone(),
                path: path.clone(),
                found: found.clone(),
            },
            Attention::MissingWorktreeParent { parent_root } => Self::MissingWorktreeParent {
                parent_root: parent_root.clone(),
            },
            Attention::WouldOverwrite { path } => Self::WouldOverwrite { path: path.clone() },
            Attention::WouldRemain { path } => Self::WouldRemain { path: path.clone() },
            Attention::HardLinkNotCreated {
                path,
                target,
                command,
            } => Self::HardLinkNotCreated {
                path: path.clone(),
                target: target.clone(),
                command: command.clone(),
            },
            Attention::TrailerUnreadable { detail } => Self::TrailerUnreadable {
                detail: detail.clone(),
            },
            Attention::PointerNotRestored { path } => {
                Self::PointerNotRestored { path: path.clone() }
            }
            // The item is still on the list, so `needs_attention` stays true and
            // the caller sees that something is there, even without a name.
            other => Self::Other {
                description: format!("{other:?}"),
            },
        }
    }
}

/// The attention list as output.
fn attention_output(items: &[Attention]) -> Vec<AttentionOutput> {
    items.iter().map(AttentionOutput::from).collect()
}

// ---------------------------------------------------------------------------
// Operation outputs
// ---------------------------------------------------------------------------

/// The answer `pack_create` and `lds pack create --json` give.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CreateOutput {
    /// Path of the written archive, or where one would have been written.
    pub out_path: String,
    /// Whether this was a dry run: nothing was written.
    pub dry_run: bool,
    /// Size of the archive on disk after compression; 0 on a dry run.
    pub compressed_bytes: u64,
    /// What went into the payload. On a dry run, the scan's plan.
    pub stats: StatsOutput,
    /// Secret-looking files that were not packed.
    pub skipped_secret: Vec<SkipOutput>,
    /// Cache directories that were dropped, each with what it held.
    pub skipped_cache: Vec<CacheOutput>,
    /// OS debris that was dropped; nothing to act on, listed so no path goes
    /// unexplained.
    pub skipped_noise: Vec<SkipOutput>,
    /// Sockets, fifos and devices that were not packed.
    pub skipped_special: Vec<SpecialOutput>,
    /// Paths that changed or vanished between the scan and the read.
    pub dropped_during_pack: Vec<DropOutput>,
    /// Files in the payload that changed while they were being packed, each with
    /// every change found. They are packed as read: the archive verifies, but
    /// what was read may not be one consistent moment of the file.
    pub changed_during_pack: Vec<ChangedOutput>,
    /// Symlinks recorded verbatim.
    pub symlinks: Vec<SymlinkOutput>,
    /// Registered git worktrees.
    pub worktrees: Vec<WorktreeOutput>,
    /// Set when the packed root is itself a worktree of another repository.
    pub worktree_of: Option<WorktreeOriginOutput>,
    /// `no_link_report` globs that suppressed at least one link.
    pub no_link_report_applied: Vec<String>,
    /// Files a `keep` glob carried past the secret rules.
    pub kept_over_secret: Vec<KeptOverSecretOutput>,
    /// Rules given on the command line for this one run, as the manifest
    /// recorded them; every list empty when there were none.
    pub command_line_rules: RuleSetOutput,
    /// True when `attention` is not empty: the one flag to branch on.
    pub needs_attention: bool,
    /// What to look at, one item per thing.
    pub attention: Vec<AttentionOutput>,
}

impl From<&CreateReport> for CreateOutput {
    fn from(report: &CreateReport) -> Self {
        let m = &report.manifest;
        Self {
            out_path: report.out_path.display().to_string(),
            dry_run: report.dry_run,
            compressed_bytes: report.compressed_bytes,
            stats: (&report.written).into(),
            skipped_secret: m.skipped_secret.iter().map(Into::into).collect(),
            skipped_cache: m.skipped_cache.iter().map(Into::into).collect(),
            skipped_noise: m.skipped_noise.iter().map(Into::into).collect(),
            skipped_special: m.skipped_special.iter().map(Into::into).collect(),
            dropped_during_pack: report.dropped_during_pack.iter().map(Into::into).collect(),
            changed_during_pack: report.changed_during_pack.iter().map(Into::into).collect(),
            symlinks: m.symlinks.iter().map(Into::into).collect(),
            worktrees: m.worktrees.iter().map(Into::into).collect(),
            worktree_of: m.worktree_of.as_ref().map(Into::into),
            no_link_report_applied: m.no_link_report_applied.clone(),
            kept_over_secret: m.kept_over_secret.iter().map(Into::into).collect(),
            command_line_rules: (&m.command_line_rules).into(),
            needs_attention: report.outcome().needs_attention(),
            attention: attention_output(&report.attention),
        }
    }
}

/// The answer `pack_restore` and `lds pack restore --json` give.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RestoreOutput {
    /// Where the project was restored, or would be.
    pub dest: String,
    /// Whether this was a prediction: nothing was written.
    pub dry_run: bool,
    /// Entries written, or that would be.
    pub entries_written: u64,
    /// Whether the destination already existed. Meaningful on a dry run.
    pub destination_exists: bool,
    /// Existing files the restore would replace (dry run only).
    pub would_overwrite: Vec<String>,
    /// Existing files the pack does not carry, which would survive (dry run
    /// only).
    pub would_remain: Vec<String>,
    /// Worktrees whose pointer files were rewritten for the new location.
    pub rewritten_worktrees: Vec<String>,
    /// Worktrees whose checkout is not on this machine.
    pub missing_worktrees: Vec<String>,
    /// Worktree pairings left unwired because the counterpart is occupied.
    pub conflicting_worktrees: Vec<WorktreeConflictOutput>,
    /// Set when this pack is a worktree and its repository is not beside it.
    pub missing_worktree_parent: Option<String>,
    /// Restored symlinks whose targets do not exist here.
    pub dangling_symlinks: Vec<SymlinkOutput>,
    /// `no_link_report` rules in force when the pack was written; informational,
    /// and not part of `needs_attention`.
    pub link_reports_suppressed: Vec<String>,
    /// Cache directories the pack dropped; regenerate as needed.
    pub regenerable_caches: Vec<CacheOutput>,
    /// Secrets the pack did not carry.
    pub secrets_not_carried: Vec<SkipOutput>,
    /// Hard links the archive carried and the restore did not create.
    pub hard_links_not_created: Vec<HardLinkOutput>,
    /// The paths or globs this restore was limited to; empty means the whole
    /// archive.
    pub selection_patterns: Vec<String>,
    /// Worktree pointer files the selection matched and a partial restore did
    /// not write (they name paths on the machine the pack came from).
    pub pointers_not_restored: Vec<String>,
    /// True when `attention` is not empty: the one flag to branch on.
    pub needs_attention: bool,
    /// What to look at, one item per thing.
    pub attention: Vec<AttentionOutput>,
}

impl From<&RestoreReport> for RestoreOutput {
    fn from(report: &RestoreReport) -> Self {
        Self {
            dest: report.dest.display().to_string(),
            dry_run: report.dry_run,
            entries_written: report.entries_written,
            destination_exists: report.destination_exists,
            would_overwrite: report.would_overwrite.clone(),
            would_remain: report.would_remain.clone(),
            rewritten_worktrees: report.rewritten_worktrees.clone(),
            missing_worktrees: report.missing_worktrees.clone(),
            conflicting_worktrees: report
                .conflicting_worktrees
                .iter()
                .map(Into::into)
                .collect(),
            missing_worktree_parent: report.missing_worktree_parent.clone(),
            dangling_symlinks: report.dangling_symlinks.iter().map(Into::into).collect(),
            link_reports_suppressed: report.link_reports_suppressed.clone(),
            regenerable_caches: report.regenerable_caches.iter().map(Into::into).collect(),
            secrets_not_carried: report.secrets_not_carried.iter().map(Into::into).collect(),
            hard_links_not_created: report
                .hard_links_not_created
                .iter()
                .map(Into::into)
                .collect(),
            selection_patterns: report.selection_patterns.clone(),
            pointers_not_restored: report.pointers_not_restored.clone(),
            needs_attention: report.needs_attention(),
            attention: attention_output(&report.attention),
        }
    }
}

/// The digest an archive's trailer is computed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DigestOutput {
    /// SHA-256.
    Sha256,
    /// A digest this lds does not know.
    Unknown,
}

impl From<DigestAlgorithm> for DigestOutput {
    fn from(d: DigestAlgorithm) -> Self {
        match d {
            DigestAlgorithm::Sha256 => Self::Sha256,
            DigestAlgorithm::Unknown => Self::Unknown,
        }
    }
}

/// How much of the archive's trailer an inspection saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrailerOutput {
    /// The whole archive was read and the trailer understood.
    Read,
    /// Only the manifest was read, so nothing is known about what the trailer
    /// holds.
    NotRead,
    /// The whole archive was read and it has no trailer: written by an older lds.
    Absent,
    /// The whole archive was read and the trailer is there but cannot be
    /// understood; `attention` says so. The archive was read, so
    /// `attention_complete` is true: what is missing is the trailer's content,
    /// and the item that says so is on the list.
    Unreadable,
}

impl From<&TrailerState> for TrailerOutput {
    fn from(state: &TrailerState) -> Self {
        match state {
            TrailerState::Read(_) => Self::Read,
            TrailerState::NotRead => Self::NotRead,
            TrailerState::Absent => Self::Absent,
            TrailerState::Unreadable { .. } => Self::Unreadable,
        }
    }
}

/// The answer `pack_inspect` and `lds pack inspect --json` give.
///
/// Reading the manifest alone does not establish integrity, and does not see
/// the trailer: `trailer` says which it was, and `attention_complete` is false
/// when `attention` is therefore a lower bound.
#[derive(Debug, Serialize, JsonSchema)]
pub struct InspectOutput {
    /// Directory name of the packed root.
    pub project_name: String,
    /// RFC 3339 time the pack was created.
    pub created_at: String,
    /// Absolute path of the root the pack was made from.
    pub source_root: String,
    /// Version of lds that wrote the pack.
    pub lds_version: String,
    /// Pack format version.
    pub format_version: u32,
    /// The digest the archive's trailer uses; null for an archive written before
    /// trailers existed.
    pub digest: Option<DigestOutput>,
    /// The scan's plan for the payload, from the manifest. What was actually
    /// written is `written`.
    pub stats: StatsOutput,
    /// What was actually written, from the trailer: null unless the trailer was
    /// read (`trailer` is `read`). It differs from `stats` when paths were
    /// dropped while the pack ran.
    pub written: Option<StatsOutput>,
    /// Secret-looking files that were not packed.
    pub skipped_secret: Vec<SkipOutput>,
    /// Cache directories that were dropped.
    pub skipped_cache: Vec<CacheOutput>,
    /// OS debris that was dropped.
    pub skipped_noise: Vec<SkipOutput>,
    /// Sockets, fifos and devices that were not packed.
    pub skipped_special: Vec<SpecialOutput>,
    /// Files that changed while they were being packed, from the trailer: empty
    /// unless the trailer was read (`trailer` is `read`), so an empty list there
    /// does not mean nothing changed.
    pub changed_during_pack: Vec<ChangedOutput>,
    /// Symlinks recorded verbatim.
    pub symlinks: Vec<SymlinkOutput>,
    /// Registered git worktrees.
    pub worktrees: Vec<WorktreeOutput>,
    /// Set when the packed root is itself a worktree of another repository.
    pub worktree_of: Option<WorktreeOriginOutput>,
    /// `no_link_report` globs that suppressed at least one link.
    pub no_link_report_applied: Vec<String>,
    /// Files a `keep` glob carried past the secret rules.
    pub kept_over_secret: Vec<KeptOverSecretOutput>,
    /// Rules given on the command line for this one run, as the manifest
    /// recorded them; every list empty when there were none.
    pub command_line_rules: RuleSetOutput,
    /// Every packed path. Present only when it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    /// Whether the trailer was read.
    pub trailer: TrailerOutput,
    /// False when the trailer was not read, so `attention` leaves out whatever
    /// the trailer would have added (paths dropped while the pack ran).
    pub attention_complete: bool,
    /// True when `attention` is not empty.
    pub needs_attention: bool,
    /// What to look at, one item per thing.
    pub attention: Vec<AttentionOutput>,
}

impl InspectOutput {
    /// Build the output from an inspection.
    ///
    /// `include_files` decides whether the path list is shown: a caller can have
    /// read the whole archive for the trailer without wanting the list.
    pub fn from_report(report: &InspectReport, include_files: bool) -> Self {
        let m = &report.record.head;
        Self {
            project_name: m.project_name.clone(),
            created_at: m.created_at.clone(),
            source_root: m.source_root.clone(),
            lds_version: m.lds_version.clone(),
            format_version: m.format_version,
            digest: m.digest.map(Into::into),
            stats: (&m.stats).into(),
            written: match &report.record.trailer {
                TrailerState::Read(summary) => Some((&summary.written).into()),
                _ => None,
            },
            skipped_secret: m.skipped_secret.iter().map(Into::into).collect(),
            skipped_cache: m.skipped_cache.iter().map(Into::into).collect(),
            skipped_noise: m.skipped_noise.iter().map(Into::into).collect(),
            skipped_special: m.skipped_special.iter().map(Into::into).collect(),
            changed_during_pack: match &report.record.trailer {
                TrailerState::Read(summary) => {
                    summary.changed_during_pack.iter().map(Into::into).collect()
                }
                _ => Vec::new(),
            },
            symlinks: m.symlinks.iter().map(Into::into).collect(),
            worktrees: m.worktrees.iter().map(Into::into).collect(),
            worktree_of: m.worktree_of.as_ref().map(Into::into),
            no_link_report_applied: m.no_link_report_applied.clone(),
            kept_over_secret: m.kept_over_secret.iter().map(Into::into).collect(),
            command_line_rules: (&m.command_line_rules).into(),
            files: if include_files {
                report.files.clone()
            } else {
                None
            },
            trailer: (&report.record.trailer).into(),
            attention_complete: !matches!(report.record.trailer, TrailerState::NotRead),
            needs_attention: report.outcome().needs_attention(),
            attention: attention_output(&report.attention),
        }
    }
}

/// The answer `pack_verify` gives.
#[derive(Debug, Serialize, JsonSchema)]
pub struct VerifyOutput {
    /// The archive that was checked, as given.
    pub archive: String,
    /// Project the archive was made from, from its manifest. Absent when the
    /// archive is too damaged for its manifest to be read (the verdict is then
    /// `failed`).
    pub project_name: Option<String>,
    /// Pack format version the archive was written in; absent for the same
    /// reason as `project_name`.
    pub format_version: Option<u32>,
    /// True when `attention` is not empty, and for a `failed` verdict even when
    /// it is: a damaged archive needs someone to look.
    pub needs_attention: bool,
    /// What to look at beyond the verdict: an archive with nothing to check
    /// against, and paths that vanished while it was being packed.
    pub attention: Vec<AttentionOutput>,
    /// The verdict, tagged by `status`. Each verdict carries only the fields
    /// that mean something for it.
    #[serde(flatten)]
    pub verdict: Verdict,
}

/// The verdict of a verification, tagged by `status`.
#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verdict {
    /// Every entry matched the digests the archive records.
    Verified {
        /// Payload entries checked (files, directories and links).
        entries: u64,
    },
    /// The archive records nothing to check it against — neither a pass nor a
    /// failure.
    Unverifiable {
        /// Why nothing could be checked.
        reason: UnverifiableReasonOutput,
    },
    /// The archive is damaged or inconsistent with its own record.
    Failed {
        /// Everything found wrong.
        problems: Vec<IntegrityProblemOutput>,
    },
}

/// Why an archive could not be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiableReasonOutput {
    /// Written before archives carried digests.
    NoDigest,
    /// Records digests in a format this lds does not know.
    UnknownDigest,
}

impl From<UnverifiableReason> for UnverifiableReasonOutput {
    fn from(reason: UnverifiableReason) -> Self {
        match reason {
            UnverifiableReason::NoDigest => Self::NoDigest,
            UnverifiableReason::UnknownDigest => Self::UnknownDigest,
        }
    }
}

/// One thing found wrong with an archive; `kind` says which.
#[derive(Debug, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrityProblemOutput {
    /// The archive could not be read to its end (truncation, corruption).
    Unreadable {
        /// The reader's own description of what went wrong.
        detail: String,
    },
    /// The manifest announces digests but no trailer follows the payload.
    TrailerMissing,
    /// A trailer is present but the manifest announces no digest.
    TrailerWithoutDigest,
    /// The trailer could not be understood.
    TrailerUnparsable {
        /// Why.
        detail: String,
    },
    /// The manifest is not the one the trailer was computed over.
    ManifestMismatch,
    /// A file's content does not match its recorded digest.
    ContentMismatch {
        /// Path relative to the project root.
        path: String,
    },
    /// An entry is not the kind that was recorded.
    KindMismatch {
        /// Path relative to the project root.
        path: String,
    },
    /// A symlink points somewhere other than what was recorded.
    TargetMismatch {
        /// Path of the link, relative to the project root.
        path: String,
    },
    /// An entry that was recorded is not in the archive.
    MissingEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// The archive holds an entry that was not recorded.
    UndeclaredEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// A path appears more than once.
    DuplicateEntry {
        /// Path relative to the project root.
        path: String,
    },
    /// An entry follows the trailer.
    EntryAfterTrailer {
        /// The entry's path as the archive names it.
        path: String,
    },
    /// Data follows the end of the archive.
    DataAfterEnd {
        /// Non-zero bytes found after the end-of-archive marker.
        bytes: u64,
    },
    /// An entry of a type a pack never contains.
    UnusableEntry {
        /// Path relative to the project root.
        path: String,
        /// What it is (device node, named pipe, hard link, ...). Not called
        /// `kind`: that name is the tag that says which problem this is.
        entry_type: String,
    },
    /// A problem a newer pack crate reports that this lds has no name for. It
    /// is still a failure; `description` says what, in the library's words.
    Other {
        /// The problem, described.
        description: String,
    },
}

impl From<&IntegrityProblem> for IntegrityProblemOutput {
    fn from(problem: &IntegrityProblem) -> Self {
        match problem {
            IntegrityProblem::Unreadable { detail } => Self::Unreadable {
                detail: detail.clone(),
            },
            IntegrityProblem::TrailerMissing => Self::TrailerMissing,
            IntegrityProblem::TrailerWithoutDigest => Self::TrailerWithoutDigest,
            IntegrityProblem::TrailerUnparsable { detail } => Self::TrailerUnparsable {
                detail: detail.clone(),
            },
            IntegrityProblem::ManifestMismatch => Self::ManifestMismatch,
            IntegrityProblem::ContentMismatch { path } => {
                Self::ContentMismatch { path: path.clone() }
            }
            IntegrityProblem::KindMismatch { path } => Self::KindMismatch { path: path.clone() },
            IntegrityProblem::TargetMismatch { path } => {
                Self::TargetMismatch { path: path.clone() }
            }
            IntegrityProblem::MissingEntry { path } => Self::MissingEntry { path: path.clone() },
            IntegrityProblem::UndeclaredEntry { path } => {
                Self::UndeclaredEntry { path: path.clone() }
            }
            IntegrityProblem::DuplicateEntry { path } => {
                Self::DuplicateEntry { path: path.clone() }
            }
            IntegrityProblem::EntryAfterTrailer { path } => {
                Self::EntryAfterTrailer { path: path.clone() }
            }
            IntegrityProblem::DataAfterEnd { bytes } => Self::DataAfterEnd { bytes: *bytes },
            IntegrityProblem::UnusableEntry { path, kind } => Self::UnusableEntry {
                path: path.clone(),
                entry_type: kind.clone(),
            },
            other => Self::Other {
                description: other.to_string(),
            },
        }
    }
}

impl VerifyOutput {
    /// Build the output for `archive` from the library's report.
    pub fn from_report(archive: &str, report: &VerifyReport) -> Self {
        let verdict = match &report.outcome {
            VerifyOutcome::Verified { entries } => Verdict::Verified { entries: *entries },
            VerifyOutcome::Unverifiable(why) => Verdict::Unverifiable {
                reason: (*why).into(),
            },
            VerifyOutcome::Failed(problems) => Verdict::Failed {
                problems: problems.iter().map(IntegrityProblemOutput::from).collect(),
            },
        };
        Self {
            archive: archive.to_string(),
            project_name: report.manifest.as_ref().map(|m| m.project_name.clone()),
            format_version: report.manifest.as_ref().map(|m| m.format_version),
            needs_attention: report.outcome().needs_attention(),
            attention: attention_output(&report.attention),
            verdict,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lds_pack::{DigestAlgorithm, Manifest, PACK_FORMAT_VERSION, Stats};

    fn report(outcome: VerifyOutcome) -> VerifyReport {
        VerifyReport {
            manifest: Some(Manifest {
                format_version: PACK_FORMAT_VERSION,
                created_at: "2026-11-28T00:00:00Z".to_string(),
                source_root: "/tmp/proj".to_string(),
                project_name: "proj".to_string(),
                lds_version: "0.25.0".to_string(),
                digest: Some(DigestAlgorithm::Sha256),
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
            }),
            outcome,
            attention: Vec::new(),
        }
    }

    /// A verified archive reports its entry count and nothing else.
    #[test]
    fn test_verified_maps_to_status_and_entries() {
        let out =
            VerifyOutput::from_report("a.pack", &report(VerifyOutcome::Verified { entries: 7 }));
        assert_eq!(out.verdict, Verdict::Verified { entries: 7 });
        assert_eq!(out.archive, "a.pack");
        assert_eq!(out.project_name.as_deref(), Some("proj"));
        assert_eq!(out.format_version, Some(PACK_FORMAT_VERSION));

        let json = serde_json::to_value(&out).expect("serialize");
        assert_eq!(json["status"], "verified");
        assert_eq!(json["entries"], 7);
        assert!(json.get("reason").is_none() && json.get("problems").is_none());
    }

    /// An archive too damaged to read its manifest still maps, with no project.
    #[test]
    fn test_unreadable_head_maps_without_project() {
        let report = VerifyReport {
            manifest: None,
            outcome: VerifyOutcome::Failed(vec![IntegrityProblem::Unreadable {
                detail: "d".to_string(),
            }]),
            attention: Vec::new(),
        };
        let out = VerifyOutput::from_report("a.pack", &report);
        assert!(matches!(out.verdict, Verdict::Failed { .. }));
        assert_eq!(out.project_name, None);
        assert_eq!(out.format_version, None);
    }

    /// An unverifiable archive carries its reason and no problems — it is not a
    /// failure.
    #[test]
    fn test_unverifiable_maps_to_reason() {
        for (why, expected) in [
            (UnverifiableReason::NoDigest, "no_digest"),
            (UnverifiableReason::UnknownDigest, "unknown_digest"),
        ] {
            let out =
                VerifyOutput::from_report("a.pack", &report(VerifyOutcome::Unverifiable(why)));
            let json = serde_json::to_value(&out).expect("serialize");
            assert_eq!(json["status"], "unverifiable");
            assert_eq!(json["reason"], expected);
            assert!(json.get("entries").is_none() && json.get("problems").is_none());
        }
    }

    /// A failed archive lists every problem, tagged by kind.
    #[test]
    fn test_failed_maps_every_problem() {
        let out = VerifyOutput::from_report(
            "a.pack",
            &report(VerifyOutcome::Failed(vec![
                IntegrityProblem::ContentMismatch {
                    path: "a.txt".to_string(),
                },
                IntegrityProblem::TrailerMissing,
                IntegrityProblem::UnusableEntry {
                    path: "p".to_string(),
                    kind: "named pipe".to_string(),
                },
            ])),
        );
        let Verdict::Failed { problems } = &out.verdict else {
            panic!("expected failed, got {:?}", out.verdict);
        };
        assert_eq!(problems.len(), 3);

        let json = serde_json::to_value(&out).expect("serialize");
        assert_eq!(json["status"], "failed");
        assert!(json.get("entries").is_none() && json.get("reason").is_none());
        assert_eq!(json["problems"][0]["kind"], "content_mismatch");
        assert_eq!(json["problems"][0]["path"], "a.txt");
        assert_eq!(json["problems"][1]["kind"], "trailer_missing");
        assert_eq!(json["problems"][2]["kind"], "unusable_entry");
        assert_eq!(json["problems"][2]["entry_type"], "named pipe");
    }

    /// Every problem the library can report has an output form (a new variant
    /// breaks the build in the `From` match; this pins the wire names).
    #[test]
    fn test_problem_kinds_have_stable_names() {
        let p = |problem: IntegrityProblem| {
            serde_json::to_value(IntegrityProblemOutput::from(&problem)).expect("serialize")["kind"]
                .as_str()
                .expect("kind")
                .to_string()
        };
        let path = || "x".to_string();
        let detail = || "d".to_string();
        assert_eq!(
            p(IntegrityProblem::Unreadable { detail: detail() }),
            "unreadable"
        );
        assert_eq!(
            p(IntegrityProblem::TrailerWithoutDigest),
            "trailer_without_digest"
        );
        assert_eq!(
            p(IntegrityProblem::TrailerUnparsable { detail: detail() }),
            "trailer_unparsable"
        );
        assert_eq!(p(IntegrityProblem::ManifestMismatch), "manifest_mismatch");
        assert_eq!(
            p(IntegrityProblem::KindMismatch { path: path() }),
            "kind_mismatch"
        );
        assert_eq!(
            p(IntegrityProblem::TargetMismatch { path: path() }),
            "target_mismatch"
        );
        assert_eq!(
            p(IntegrityProblem::MissingEntry { path: path() }),
            "missing_entry"
        );
        assert_eq!(
            p(IntegrityProblem::UndeclaredEntry { path: path() }),
            "undeclared_entry"
        );
        assert_eq!(
            p(IntegrityProblem::DuplicateEntry { path: path() }),
            "duplicate_entry"
        );
        assert_eq!(
            p(IntegrityProblem::EntryAfterTrailer { path: path() }),
            "entry_after_trailer"
        );
        assert_eq!(p(IntegrityProblem::TrailerMissing), "trailer_missing");
        assert_eq!(
            p(IntegrityProblem::ContentMismatch { path: path() }),
            "content_mismatch"
        );
        assert_eq!(
            p(IntegrityProblem::UnusableEntry {
                path: path(),
                kind: "named pipe".to_string()
            }),
            "unusable_entry"
        );
        assert_eq!(
            p(IntegrityProblem::DataAfterEnd { bytes: 3 }),
            "data_after_end"
        );
    }

    /// The generated schema names every field of the output, so a client reading
    /// `outputSchema` sees the whole shape: the common fields at the top, and
    /// each verdict with only its own fields.
    #[test]
    fn test_schema_has_every_field() {
        let schema = serde_json::to_value(schemars::schema_for!(VerifyOutput)).expect("schema");
        let props = schema["properties"].as_object().expect("properties");
        for field in ["archive", "project_name", "format_version"] {
            assert!(
                props.contains_key(field),
                "schema lacks `{field}`: {schema}"
            );
        }
        let variants = schema["oneOf"].as_array().expect("one schema per verdict");
        let fields_of = |status: &str| -> Vec<String> {
            let variant = variants
                .iter()
                .find(|v| v["properties"]["status"]["const"] == status)
                .unwrap_or_else(|| panic!("no `{status}` variant: {schema}"));
            variant["properties"]
                .as_object()
                .expect("properties")
                .keys()
                .cloned()
                .collect()
        };
        assert!(fields_of("verified").contains(&"entries".to_string()));
        assert!(fields_of("unverifiable").contains(&"reason".to_string()));
        assert!(fields_of("failed").contains(&"problems".to_string()));
    }

    // ------------------------------------------------------------------
    // create / restore / inspect outputs
    // ------------------------------------------------------------------

    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    /// A small project that has one of most things a report can list: a secret,
    /// a cache holding a credential, noise, a link leaving the root, and a
    /// socket. Returns the archive path.
    fn small_archive(dir: &Path) -> std::path::PathBuf {
        let root = dir.join("proj");
        fs::create_dir_all(root.join("src")).expect("mkdir");
        fs::write(root.join("src/a.txt"), "a").expect("write");
        fs::write(root.join(".env"), "S=1").expect("write");
        fs::write(root.join(".DS_Store"), "x").expect("write");
        fs::create_dir_all(root.join("node_modules")).expect("mkdir");
        fs::write(root.join("node_modules/.npmrc"), "t").expect("write");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/definitely/not/here", root.join("out-link"))
                .expect("symlink");
            let _sock = std::os::unix::net::UnixListener::bind(root.join("s.sock")).expect("bind");
            // Keep the socket's inode: the file stays after the listener drops.
            std::mem::forget(_sock);
        }
        let out = dir.join("proj.pack");
        lds_pack::create(&lds_pack::CreateOptions::new(&root, &out, "0.25.0")).expect("create");
        out
    }

    fn keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// Every key the old hand-written `pack_create` JSON had is still there, and
    /// each nested part has exactly the shape the pack crate's own serde gives it
    /// — which is what the old JSON was.
    #[test]
    fn test_create_output_keeps_every_old_key_and_shape() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("a.txt"), "a").expect("write");
        fs::write(root.join(".env"), "S=1").expect("write");
        fs::create_dir_all(root.join("node_modules")).expect("mkdir");
        fs::write(root.join("node_modules/.npmrc"), "t").expect("write");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/definitely/not/here", root.join("out-link")).expect("link");
        let report = lds_pack::create(&lds_pack::CreateOptions::new(
            &root,
            dir.path().join("proj.pack"),
            "0.25.0",
        ))
        .expect("create");

        let json = serde_json::to_value(CreateOutput::from(&report)).expect("serialize");

        for key in [
            "out_path",
            "dry_run",
            "compressed_bytes",
            "stats",
            "skipped_secret",
            "skipped_cache",
            "skipped_noise",
            "skipped_special",
            "dropped_during_pack",
            "symlinks",
            "worktrees",
            "worktree_of",
            "no_link_report_applied",
            "kept_over_secret",
            "command_line_rules",
        ] {
            assert!(json.get(key).is_some(), "lost `{key}`: {json}");
        }
        let m = &report.manifest;
        assert_eq!(
            json["stats"],
            serde_json::to_value(&report.written).unwrap()
        );
        assert_eq!(
            json["skipped_secret"],
            serde_json::to_value(&m.skipped_secret).unwrap()
        );
        assert_eq!(
            json["skipped_cache"],
            serde_json::to_value(&m.skipped_cache).unwrap()
        );
        assert_eq!(
            json["skipped_noise"],
            serde_json::to_value(&m.skipped_noise).unwrap()
        );
        assert_eq!(
            json["skipped_special"],
            serde_json::to_value(&m.skipped_special).unwrap()
        );
        assert_eq!(json["symlinks"], serde_json::to_value(&m.symlinks).unwrap());
        assert_eq!(
            json["worktrees"],
            serde_json::to_value(&m.worktrees).unwrap()
        );
        assert_eq!(json["worktree_of"], Value::Null);
        assert_eq!(
            json["kept_over_secret"],
            serde_json::to_value(&m.kept_over_secret).unwrap()
        );
        assert!(
            !json["skipped_cache"][0]["secrets"]
                .as_array()
                .expect("secrets")
                .is_empty(),
            "the credential inside the cache is listed: {json}"
        );

        // Only additions beside the old keys.
        let mut expected: Vec<String> = [
            "out_path",
            "dry_run",
            "compressed_bytes",
            "stats",
            "skipped_secret",
            "skipped_cache",
            "skipped_noise",
            "skipped_special",
            "dropped_during_pack",
            "changed_during_pack",
            "symlinks",
            "worktrees",
            "worktree_of",
            "no_link_report_applied",
            "kept_over_secret",
            "command_line_rules",
            "needs_attention",
            "attention",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        expected.sort();
        assert_eq!(keys(&json), expected);

        assert_eq!(json["needs_attention"], true);
        let kinds: Vec<&str> = json["attention"]
            .as_array()
            .expect("attention")
            .iter()
            .map(|a| a["kind"].as_str().expect("kind"))
            .collect();
        assert!(kinds.contains(&"secret_not_carried"), "{kinds:?}");
        assert!(kinds.contains(&"secret_in_cache"), "{kinds:?}");
        #[cfg(unix)]
        assert!(kinds.contains(&"outside_symlink"), "{kinds:?}");
    }

    /// The same for the hand-written `pack_restore` JSON.
    #[test]
    fn test_restore_output_keeps_every_old_key_and_shape() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_archive(dir.path());
        let report = lds_pack::restore(&lds_pack::RestoreOptions::new(
            &archive,
            dir.path().join("restored"),
        ))
        .expect("restore");

        let json = serde_json::to_value(RestoreOutput::from(&report)).expect("serialize");

        let mut expected: Vec<String> = [
            "dest",
            "dry_run",
            "entries_written",
            "destination_exists",
            "would_overwrite",
            "would_remain",
            "rewritten_worktrees",
            "missing_worktrees",
            "conflicting_worktrees",
            "missing_worktree_parent",
            "dangling_symlinks",
            "link_reports_suppressed",
            "regenerable_caches",
            "secrets_not_carried",
            "hard_links_not_created",
            "needs_attention",
            "attention",
            // Added by the partial restore; the keys above are unchanged.
            "selection_patterns",
            "pointers_not_restored",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        expected.sort();
        assert_eq!(keys(&json), expected);
        assert_eq!(json["selection_patterns"], json!([]));
        assert_eq!(json["pointers_not_restored"], json!([]));

        assert_eq!(json["dest"], report.dest.display().to_string());
        assert_eq!(json["missing_worktree_parent"], Value::Null);
        assert_eq!(
            json["secrets_not_carried"],
            serde_json::to_value(&report.secrets_not_carried).unwrap()
        );
        assert_eq!(
            json["regenerable_caches"],
            serde_json::to_value(&report.regenerable_caches).unwrap()
        );
        assert_eq!(
            json["dangling_symlinks"],
            serde_json::to_value(&report.dangling_symlinks).unwrap()
        );
        assert_eq!(json["needs_attention"], true);
    }

    /// The same for the hand-written `pack_inspect` JSON, plus the additions.
    #[test]
    fn test_inspect_output_keeps_every_old_key_and_adds_the_new_ones() {
        let dir = TempDir::new().expect("tempdir");
        let archive = small_archive(dir.path());

        let head = lds_pack::inspect_report(&archive, false).expect("head");
        let json = serde_json::to_value(InspectOutput::from_report(&head, false)).expect("json");
        let mut expected: Vec<String> = [
            "project_name",
            "created_at",
            "source_root",
            "lds_version",
            "format_version",
            "stats",
            "skipped_secret",
            "skipped_cache",
            "skipped_noise",
            "skipped_special",
            "symlinks",
            "worktrees",
            "worktree_of",
            "no_link_report_applied",
            "kept_over_secret",
            // additions
            "command_line_rules",
            "digest",
            "written",
            "changed_during_pack",
            "trailer",
            "attention_complete",
            "needs_attention",
            "attention",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        expected.sort();
        assert_eq!(keys(&json), expected, "no `files` unless asked for");
        assert_eq!(json["digest"], "sha256");
        assert_eq!(json["trailer"], "not_read");
        assert_eq!(json["attention_complete"], false);
        assert_eq!(
            json["stats"],
            serde_json::to_value(&head.record.head.stats).unwrap()
        );
        assert_eq!(
            json["written"],
            Value::Null,
            "the trailer was not read, so nothing is known about what was written"
        );

        let whole = lds_pack::inspect_report(&archive, true).expect("whole");
        let json = serde_json::to_value(InspectOutput::from_report(&whole, true)).expect("json");
        assert_eq!(json["trailer"], "read");
        assert_eq!(json["attention_complete"], true);
        assert_eq!(
            json["written"],
            serde_json::to_value(StatsOutput::from(match &whole.record.trailer {
                lds_pack::TrailerState::Read(summary) => &summary.written,
                other => panic!("expected the trailer to be read, got {other:?}"),
            }))
            .unwrap(),
            "`written` is the trailer's count, beside the manifest's `stats`"
        );
        assert!(
            json["files"]
                .as_array()
                .expect("files")
                .contains(&json!("src/a.txt")),
            "{json}"
        );

        // Read whole but the list not asked for: the key stays absent.
        let json = serde_json::to_value(InspectOutput::from_report(&whole, false)).expect("json");
        assert!(json.get("files").is_none());
        assert_eq!(json["trailer"], "read");
    }

    /// An archive without a trailer says `absent`, and its attention is complete:
    /// the whole archive was read and there was nothing more to find.
    #[test]
    fn test_inspect_output_of_an_old_archive_is_absent_and_complete() {
        use lds_pack::{TrailerState, inspect_report};
        let dir = TempDir::new().expect("tempdir");
        let archive = small_archive(dir.path());
        let mut report = inspect_report(&archive, true).expect("report");
        report.record.trailer = TrailerState::Absent;

        let json = serde_json::to_value(InspectOutput::from_report(&report, false)).expect("json");
        assert_eq!(json["trailer"], "absent");
        assert_eq!(json["attention_complete"], true);
    }

    /// A broken trailer reads as `unreadable` and an attention item, and the
    /// archive having been read, the attention list is complete.
    #[test]
    fn test_inspect_output_of_an_unreadable_trailer() {
        use lds_pack::{TrailerState, inspect_report};
        let dir = TempDir::new().expect("tempdir");
        let archive = small_archive(dir.path());
        let mut report = inspect_report(&archive, true).expect("report");
        report.record.trailer = TrailerState::Unreadable {
            detail: "garbled".to_string(),
        };
        report.attention = lds_pack::of_record(&report.record, lds_pack::Operation::Inspect);

        let json = serde_json::to_value(InspectOutput::from_report(&report, false)).expect("json");
        assert_eq!(json["trailer"], "unreadable");
        assert_eq!(json["attention_complete"], true);
        assert_eq!(json["written"], Value::Null);
        assert!(
            json["attention"]
                .as_array()
                .expect("attention")
                .contains(&json!({"kind": "trailer_unreadable", "detail": "garbled"})),
            "{json}"
        );
    }

    /// The nested outputs that have no counterpart in the old JSON blocks —
    /// conflicts, hard links and drops — serialize exactly as the pack crate's
    /// own records do, which is what the old blocks sent.
    #[test]
    fn test_nested_outputs_match_the_records_they_replace() {
        use lds_pack::{DropCause, DroppedRecord, HardLinkRecord, SpecialKind, WorktreeConflict};

        let conflicts = vec![WorktreeConflict {
            name: "w".to_string(),
            path: "/p".to_string(),
            found: "a repo".to_string(),
        }];
        let out: Vec<WorktreeConflictOutput> = conflicts.iter().map(Into::into).collect();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::to_value(&conflicts).unwrap()
        );

        let links = vec![HardLinkRecord {
            path: "l".to_string(),
            target: "payload/t".to_string(),
            command: "ln 'a' 'b'".to_string(),
        }];
        let out: Vec<HardLinkOutput> = links.iter().map(Into::into).collect();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::to_value(&links).unwrap()
        );

        let rec = |cause| DroppedRecord {
            path: "x".to_string(),
            cause,
        };
        let drops = vec![
            rec(DropCause::Vanished),
            rec(DropCause::BecameSpecial {
                kind: SpecialKind::Fifo,
            }),
            rec(DropCause::BecameSymlink),
            rec(DropCause::BecameDir),
            rec(DropCause::BecameFile),
            rec(DropCause::AncestorNotADirectory {
                ancestor: "d".to_string(),
            }),
            rec(DropCause::Other),
        ];
        let out: Vec<DropOutput> = drops.iter().map(Into::into).collect();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::to_value(&drops).unwrap(),
            "the cause is flattened into the record, as in the trailer"
        );
    }

    /// Every attention item maps to its own `kind`, and the dropped item spells
    /// its cause out in flat fields (its trailer shape would clash with `kind`).
    #[test]
    fn test_attention_output_kinds_and_dropped_detail() {
        use lds_pack::{DropCause, SpecialKind};
        let p = || "x".to_string();
        let items = vec![
            (
                Attention::SecretNotCarried { path: p() },
                "secret_not_carried",
            ),
            (
                Attention::SecretInCache {
                    cache: p(),
                    path: p(),
                },
                "secret_in_cache",
            ),
            (
                Attention::OutsideSymlink {
                    path: p(),
                    target: p(),
                },
                "outside_symlink",
            ),
            (
                Attention::WorktreePackedSeparately {
                    name: p(),
                    source_path: p(),
                },
                "worktree_packed_separately",
            ),
            (Attention::IsWorktree { parent_root: p() }, "is_worktree"),
            (
                Attention::TrailerUnreadable { detail: p() },
                "trailer_unreadable",
            ),
            (
                Attention::Unverifiable {
                    reason: UnverifiableReason::NoDigest,
                },
                "unverifiable",
            ),
            (
                Attention::DanglingSymlink {
                    path: p(),
                    target: p(),
                },
                "dangling_symlink",
            ),
            (Attention::MissingWorktree { name: p() }, "missing_worktree"),
            (
                Attention::ConflictingWorktree {
                    name: p(),
                    path: p(),
                    found: p(),
                },
                "conflicting_worktree",
            ),
            (
                Attention::MissingWorktreeParent { parent_root: p() },
                "missing_worktree_parent",
            ),
            (Attention::WouldOverwrite { path: p() }, "would_overwrite"),
            (Attention::WouldRemain { path: p() }, "would_remain"),
            (
                Attention::HardLinkNotCreated {
                    path: p(),
                    target: p(),
                    command: p(),
                },
                "hard_link_not_created",
            ),
            (
                Attention::PointerNotRestored { path: p() },
                "pointer_not_restored",
            ),
        ];
        for (item, kind) in &items {
            let json = serde_json::to_value(AttentionOutput::from(item)).expect("json");
            assert_eq!(json["kind"], *kind);
        }

        let special = serde_json::to_value(AttentionOutput::from(&Attention::DroppedDuringPack {
            path: "s".to_string(),
            cause: DropCause::BecameSpecial {
                kind: SpecialKind::Socket,
            },
        }))
        .expect("json");
        // The cause is the typed value `dropped_during_pack` uses, nested under
        // `cause`; its own `kind` (for a special file) sits inside it, clear of
        // the item's `kind` tag.
        assert_eq!(
            special,
            json!({
                "kind": "dropped_during_pack",
                "path": "s",
                "cause": {"cause": "became_special", "kind": "socket"},
            })
        );
        let ancestor = serde_json::to_value(AttentionOutput::from(&Attention::DroppedDuringPack {
            path: "d/x".to_string(),
            cause: DropCause::AncestorNotADirectory {
                ancestor: "d".to_string(),
            },
        }))
        .expect("json");
        assert_eq!(
            ancestor["cause"],
            json!({"cause": "ancestor_not_a_directory", "ancestor": "d"})
        );
        let vanished = serde_json::to_value(AttentionOutput::from(&Attention::DroppedDuringPack {
            path: "g".to_string(),
            cause: DropCause::Vanished,
        }))
        .expect("json");
        assert_eq!(vanished["cause"], json!({"cause": "vanished"}));
        assert_eq!(vanished["kind"], "dropped_during_pack");
    }

    /// A report of a clean one-file project, made to say that it recorded
    /// `changed`: the record, the list and the attention are rebuilt the way a
    /// real run builds them (the run's own write cannot be made to race from
    /// here).
    fn create_report_that_recorded(changed: Vec<ChangedRecord>) -> CreateReport {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("proj");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("a.txt"), "a").expect("write");
        let mut report = lds_pack::create(&lds_pack::CreateOptions::new(
            &root,
            dir.path().join("proj.pack"),
            "0.25.0",
        ))
        .expect("create");
        assert!(report.attention.is_empty(), "the starting point is clean");

        report.changed_during_pack = changed.clone();
        match &mut report.record.trailer {
            TrailerState::Read(summary) => summary.changed_during_pack = changed,
            other => panic!("expected the trailer to be read, got {other:?}"),
        }
        report.attention = lds_pack::of_record(&report.record, lds_pack::Operation::Create);
        report
    }

    fn grew_record() -> ChangedRecord {
        ChangedRecord {
            path: "log.txt".to_string(),
            changes: vec![ChangeKind::Grew { truncated_bytes: 1 }],
        }
    }

    /// Every change spells out its own fields under a `change` tag, and the
    /// attention item nests the list under `changes` beside its own `kind`.
    #[test]
    fn test_change_output_shapes() {
        let record = ChangedRecord {
            path: "db".to_string(),
            changes: vec![
                ChangeKind::ReplacedSinceScan,
                ChangeKind::Shrank { padded_bytes: 5 },
                ChangeKind::Grew { truncated_bytes: 1 },
                ChangeKind::Modified,
                ChangeKind::Replaced,
                ChangeKind::NotRechecked {
                    detail: "the path: denied".to_string(),
                },
            ],
        };
        let json = serde_json::to_value(ChangedOutput::from(&record)).expect("json");
        assert_eq!(
            json,
            json!({
                "path": "db",
                "changes": [
                    {"change": "replaced_since_scan"},
                    {"change": "shrank", "padded_bytes": 5},
                    {"change": "grew", "truncated_bytes": 1},
                    {"change": "modified"},
                    {"change": "replaced"},
                    {"change": "not_rechecked", "detail": "the path: denied"},
                ],
            })
        );
        assert_eq!(
            serde_json::to_value(ChangeOutput::from(&ChangeKind::Other)).unwrap(),
            json!({"change": "other"}),
            "a change this lds has no name for is still a change"
        );

        let item = serde_json::to_value(AttentionOutput::from(&Attention::ChangedDuringPack {
            path: "db".to_string(),
            changes: record.changes.clone(),
        }))
        .expect("json");
        assert_eq!(item["kind"], "changed_during_pack");
        assert_eq!(item["path"], "db");
        assert_eq!(item["changes"], json["changes"]);
    }

    /// A create report with a file that grew while it was packed lists it under
    /// `changed_during_pack` and as an attention item, and needs attention.
    #[test]
    fn test_create_output_with_a_changed_file_needs_attention() {
        let report = create_report_that_recorded(vec![grew_record()]);
        let json = serde_json::to_value(CreateOutput::from(&report)).expect("json");

        assert_eq!(
            json["changed_during_pack"],
            json!([{"path": "log.txt", "changes": [{"change": "grew", "truncated_bytes": 1}]}])
        );
        assert_eq!(json["needs_attention"], true);
        assert_eq!(
            json["attention"],
            json!([{
                "kind": "changed_during_pack",
                "path": "log.txt",
                "changes": [{"change": "grew", "truncated_bytes": 1}],
            }])
        );
    }

    /// A file whose only change is that it was replaced since the scan is
    /// listed under `changed_during_pack` but does not make the run need
    /// attention.
    #[test]
    fn test_create_output_with_only_replaced_since_scan_is_not_attention() {
        let report = create_report_that_recorded(vec![ChangedRecord {
            path: "saved.txt".to_string(),
            changes: vec![ChangeKind::ReplacedSinceScan],
        }]);
        let json = serde_json::to_value(CreateOutput::from(&report)).expect("json");

        assert_eq!(
            json["changed_during_pack"],
            json!([{"path": "saved.txt", "changes": [{"change": "replaced_since_scan"}]}])
        );
        assert_eq!(json["needs_attention"], false);
        assert_eq!(json["attention"], json!([]));
    }

    /// A run that changed nothing has an empty list, not a missing key.
    #[test]
    fn test_create_output_without_changes_has_an_empty_list() {
        let report = create_report_that_recorded(Vec::new());
        let json = serde_json::to_value(CreateOutput::from(&report)).expect("json");
        assert_eq!(json["changed_during_pack"], json!([]));
        assert_eq!(json["needs_attention"], false);
    }

    /// Inspect lists the changes only from a trailer it read, and the item is on
    /// its attention list; a head-only inspect says nothing about them.
    #[test]
    fn test_inspect_output_lists_changes_only_from_a_read_trailer() {
        use lds_pack::{TrailerState, inspect_report};
        let dir = TempDir::new().expect("tempdir");
        let archive = small_archive(dir.path());
        let mut whole = inspect_report(&archive, true).expect("whole");
        match &mut whole.record.trailer {
            TrailerState::Read(summary) => summary.changed_during_pack = vec![grew_record()],
            other => panic!("expected the trailer to be read, got {other:?}"),
        }
        whole.attention = lds_pack::of_record(&whole.record, lds_pack::Operation::Inspect);

        let json = serde_json::to_value(InspectOutput::from_report(&whole, false)).expect("json");
        assert_eq!(
            json["changed_during_pack"],
            json!([{"path": "log.txt", "changes": [{"change": "grew", "truncated_bytes": 1}]}])
        );
        assert!(
            json["attention"]
                .as_array()
                .expect("attention")
                .iter()
                .any(|a| a["kind"] == "changed_during_pack" && a["path"] == "log.txt"),
            "{json}"
        );

        let head = inspect_report(&archive, false).expect("head");
        assert!(matches!(head.record.trailer, TrailerState::NotRead));
        let json = serde_json::to_value(InspectOutput::from_report(&head, false)).expect("json");
        assert_eq!(json["changed_during_pack"], json!([]));
    }

    /// A failed verification needs someone to look even though it lists nothing:
    /// `needs_attention` comes from the outcome, as `exit 1` does, and cannot say
    /// false beside `status: failed`.
    #[test]
    fn test_failed_verify_needs_attention() {
        let failed = report(VerifyOutcome::Failed(vec![
            IntegrityProblem::TrailerMissing,
        ]));
        assert!(failed.attention.is_empty(), "the case under test");
        let json =
            serde_json::to_value(VerifyOutput::from_report("a.pack", &failed)).expect("json");
        assert_eq!(json["status"], "failed");
        assert_eq!(json["attention"], json!([]));
        assert_eq!(json["needs_attention"], true);
    }

    /// `needs_attention` is false only when there is nothing to look at, in each
    /// output.
    #[test]
    fn test_needs_attention_is_false_only_for_a_plain_success() {
        let dir = TempDir::new().expect("tempdir");
        let clean_root = dir.path().join("clean");
        fs::create_dir_all(&clean_root).expect("mkdir");
        fs::write(clean_root.join("a.txt"), "a").expect("write");
        let clean = lds_pack::create(&lds_pack::CreateOptions::new(
            &clean_root,
            dir.path().join("clean.pack"),
            "0.25.0",
        ))
        .expect("create");
        let json = serde_json::to_value(CreateOutput::from(&clean)).expect("json");
        assert_eq!(json["needs_attention"], false);
        assert_eq!(json["attention"], json!([]));

        let report = lds_pack::verify_archive(&dir.path().join("clean.pack")).expect("verify");
        let json =
            serde_json::to_value(VerifyOutput::from_report("clean.pack", &report)).expect("json");
        assert_eq!(json["needs_attention"], false);
        assert_eq!(json["status"], "verified");
        assert_eq!(json["attention"], json!([]));
    }

    /// A schema property that accepts anything tells a client nothing; no
    /// output type may have one. Walks every `properties` map in the schema,
    /// including the ones under `$defs`.
    fn assert_no_untyped_property(name: &str, schema: &Value) {
        fn walk(name: &str, at: &str, value: &Value) {
            match value {
                Value::Object(map) => {
                    if let Some(Value::Object(props)) = map.get("properties") {
                        for (field, schema) in props {
                            let untyped = match schema {
                                Value::Bool(true) => true,
                                Value::Object(o) => o.is_empty(),
                                _ => false,
                            };
                            assert!(!untyped, "{name}: `{at}.{field}` has no type in the schema");
                        }
                    }
                    for (key, v) in map {
                        walk(name, &format!("{at}/{key}"), v);
                    }
                }
                Value::Array(items) => {
                    for (i, v) in items.iter().enumerate() {
                        walk(name, &format!("{at}[{i}]"), v);
                    }
                }
                _ => {}
            }
        }
        walk(name, "", schema);
    }

    /// The generated schema of every output has typed fields only, and names the
    /// fields a program branches on.
    #[test]
    fn test_schemas_have_no_untyped_property() {
        let create = serde_json::to_value(schemars::schema_for!(CreateOutput)).expect("schema");
        let restore = serde_json::to_value(schemars::schema_for!(RestoreOutput)).expect("schema");
        let inspect = serde_json::to_value(schemars::schema_for!(InspectOutput)).expect("schema");
        let verify = serde_json::to_value(schemars::schema_for!(VerifyOutput)).expect("schema");
        for (name, schema) in [
            ("CreateOutput", &create),
            ("RestoreOutput", &restore),
            ("InspectOutput", &inspect),
            ("VerifyOutput", &verify),
        ] {
            assert_no_untyped_property(name, schema);
            let props = schema["properties"].as_object().expect("properties");
            for field in ["needs_attention", "attention"] {
                assert!(props.contains_key(field), "{name} lacks `{field}`");
            }
        }
        for (name, schema) in [("CreateOutput", &create), ("InspectOutput", &inspect)] {
            assert!(
                schema["properties"].get("changed_during_pack").is_some(),
                "{name} lacks `changed_during_pack`"
            );
        }
        for field in ["trailer", "attention_complete", "digest", "files"] {
            assert!(
                inspect["properties"].get(field).is_some(),
                "InspectOutput lacks `{field}`"
            );
        }
    }

    /// The walk itself catches an untyped field, so the test above is not
    /// vacuous.
    #[test]
    #[should_panic(expected = "has no type in the schema")]
    fn test_untyped_property_walk_catches_an_untyped_field() {
        #[derive(Serialize, JsonSchema)]
        struct Loose {
            anything: Value,
        }
        let schema = serde_json::to_value(schemars::schema_for!(Loose)).expect("schema");
        assert_no_untyped_property("Loose", &schema);
    }

    /// The config's `[pack]` section becomes the overrides field for field.
    #[test]
    fn test_overrides_from_config() {
        let mut config = Config::default();
        config.pack.secret_globs = vec!["*.key".to_string()];
        config.pack.cache_dirs = vec!["out".to_string()];
        config.pack.keep = vec!["docs/*.key".to_string()];
        config.pack.no_link_report = vec!["shared".to_string()];

        let overrides = overrides_from_config(&config);
        assert_eq!(overrides.secret_globs, vec!["*.key".to_string()]);
        assert_eq!(overrides.cache_dirs, vec!["out".to_string()]);
        assert_eq!(overrides.keep, vec!["docs/*.key".to_string()]);
        assert_eq!(overrides.no_link_report, vec!["shared".to_string()]);
    }
}

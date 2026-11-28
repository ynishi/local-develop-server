//! Pack a whole project into one portable archive, and put it back.
//!
//! An `lds` pack is not a source tarball and not a `git bundle`. It carries the
//! project as it actually exists on the machine:
//!
//! - the **`.git` directory itself**, copied wholesale — so stashes, the
//!   reflog, local-only branches, and objects no ref points at all come along.
//!   A bundle is assembled from an enumerated set of refs, and everything
//!   outside that set is quietly left behind; copying the directory means there
//!   is no set to enumerate and nothing to forget.
//! - the **untracked local state** that ordinarily never leaves the machine:
//!   a `workspace/` tree, journal databases, sandbox snapshots, agent and
//!   editor dotfiles.
//!
//! Three things are treated specially:
//!
//! | | treatment |
//! |---|---|
//! | secrets (`.env`, `*.pem`, …) | **not packed**, reported instead — moving credentials is the operator's own business |
//! | caches (`target/`, `node_modules/`, …) | **not packed**, recorded — regenerable by definition |
//! | symlinks | packed as links, never followed; reported so a restore elsewhere can name what dangles |
//!
//! A symlink is reported because it is a problem: it breaks when the project
//! lands somewhere else. The exception is a directory that is *meant* to be
//! links — a shared dotfile tree, say — where the operator already knows and
//! the entries are noise hiding the links that do need attention. Name such a
//! path in `[pack] no_link_report` and its links are packed without being
//! reported. There is no default and no directory name this crate treats as
//! special.
//!
//! Every rule that fired is named in the manifest, including that one. The
//! reports exist to be acted on and scripted against, so a rule that quietly
//! changed what a report contains would send the reader after the wrong thing;
//! `no_link_report_applied` keeps "no links here" and "links hidden here"
//! distinguishable, and `kept_over_secret` names any file a `keep` glob carried
//! past the secret list.
//!
//! # Integrity
//!
//! An archive can vouch for itself. Every archive ends with a trailer entry
//! (`pack.trailer.toml`) recording the SHA-256 of every payload file, the kind
//! of every other entry, and the hash of the manifest; the zstd stream carries
//! its own frame checksum besides. [`verify_archive`] reads the whole archive
//! and checks it against that record, needing nothing but the archive.
//!
//! [`inspect`] reads only the manifest at the head and says nothing about
//! whether the rest of the archive is intact. An archive written before
//! trailers existed has nothing to check against: verifying it reports
//! [`VerifyOutcome::Unverifiable`], which is neither a pass nor a failure.
//!
//! # Results a program can read
//!
//! Every operation's report carries an [`Attention`] list — the items a caller
//! should look at, empty when there are none — and an `outcome()` that folds it
//! into [`Outcome::Success`], [`Outcome::Attention`] or [`Outcome::Failure`].
//! A reader that saw only the manifest says so through [`TrailerState`] in its
//! [`PackRecord`], so "the trailer reported nothing" and "nobody read the
//! trailer" cannot be mistaken for each other.
//!
//! # Example
//!
//! ```no_run
//! use lds_pack::{CreateOptions, RestoreOptions, create, restore};
//!
//! let report = create(&CreateOptions::new("/path/to/proj", "proj.pack", "0.13.3"))?;
//! println!("packed {} files", report.manifest.stats.file_count);
//!
//! let restored = restore(&RestoreOptions::new("proj.pack", "/tmp/proj"))?;
//! if restored.needs_attention() {
//!     println!("{} symlinks dangle here", restored.dangling_symlinks.len());
//! }
//! # Ok::<(), lds_pack::PackError>(())
//! ```

pub mod attention;
mod contained;
pub mod create;
pub mod error;
pub mod inspect;
pub mod integrity;
pub mod manifest;
pub mod record;
pub mod restore;
pub mod rules;
pub mod scan;
pub(crate) mod trailer;

pub use attention::{Attention, Operation, Outcome, of_record};
pub use create::{CreateOptions, CreateReport, DEFAULT_COMPRESSION_LEVEL, create};
pub use error::PackError;
pub use inspect::{
    InspectReport, inspect, inspect_full, inspect_report, list_payload_paths, verify,
};
pub use integrity::{
    IntegrityProblem, UnverifiableReason, VerifyOutcome, VerifyReport, verify_archive,
};
pub use manifest::{
    CacheRecord, DigestAlgorithm, KeptOverSecret, MANIFEST_NAME, Manifest, PACK_FORMAT_VERSION,
    RuleSet, SkipRecord, SpecialKind, SpecialRecord, Stats, SymlinkRecord, WorktreeOrigin,
    WorktreeRecord,
};
pub use record::{PackRecord, TrailerState, TrailerSummary};
pub use restore::{
    HardLinkRecord, RestoreOptions, RestoreReport, Selection, WorktreeConflict, restore,
};
pub use rules::{DEFAULT_CACHE_DIRS, DEFAULT_KEEP, DEFAULT_SECRET_GLOBS, PackRules, RuleOverrides};
pub use scan::{EntryClass, FileId, Scan, scan, scan_with};
pub use trailer::{ChangeKind, ChangedRecord, DropCause, DroppedRecord, describe_changes};

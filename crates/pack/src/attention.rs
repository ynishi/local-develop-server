//! The one place that decides what a caller must look at.
//!
//! Every operation ends the same way: the work succeeded, and either nothing
//! needs doing or something does — a secret that was not carried, a symlink that
//! will dangle, a path that vanished while the pack ran. Which of those two a run
//! was is what an unattended caller branches on, so it has to come from one rule
//! rather than from a `bool` computed separately beside each report.
//!
//! [`Attention`] is that rule's output: a list of items, empty when nothing
//! needs doing. [`of_record`] builds the items that come from the archive;
//! `restore` and `verify` add the ones only they can know (what is on *this*
//! machine, whether the archive could be checked). [`Outcome`] folds the list
//! into the three results a run can have.
//!
//! The table below is the contract. An item the archive records is not
//! automatically an item for every operation: a restore decides about symlinks
//! and worktrees from what it finds on the machine it runs on, so the archive's
//! own record of them must not override that decision.
//!
//! | item | create | inspect | verify | restore |
//! |---|---|---|---|---|
//! | `SecretNotCarried` | yes | yes | - | yes (the selected ones, in a partial restore) |
//! | `SecretInCache` | yes | yes | - | - |
//! | `OutsideSymlink` | yes | yes | - | - (restore tests `DanglingSymlink` here) |
//! | `WorktreePackedSeparately`, `IsWorktree` | yes | yes | - | - (restore tests `MissingWorktree` and friends here) |
//! | `ChangedDuringPack` | yes (trailer read) | yes (trailer read) | yes (trailer read) | yes (trailer read; the selected ones) |
//! | `DroppedDuringPack` | yes (trailer read) | yes (trailer read) | yes (trailer read) | yes (trailer read; the selected ones) |
//! | `TrailerUnreadable` (trailer present, broken) | - | yes | - (a failed check) | yes |
//! | `Unverifiable` | - | - | verify adds it | - |
//! | restore's own items, `PointerNotRestored` included | - | - | - | restore adds them |
//!
//! `kept_over_secret`, `skipped_special` and `skipped_noise` appear nowhere:
//! each is a decision someone made or debris nobody acts on, already recorded in
//! the manifest.
//!
//! A file whose only recorded change is
//! [`ChangeKind::ReplacedSinceScan`] is recorded in the trailer but is not an
//! item either; see [`of_record`].

use crate::integrity::UnverifiableReason;
use crate::record::{PackRecord, TrailerState};
use crate::restore::{Selection, selected_records};
use crate::trailer::{ChangeKind, DropCause};

/// One thing a caller should look at after an operation.
///
/// This is a domain value and carries no serialization of its own: how it is
/// worded for a program or a person is the caller's business.
///
/// Non-exhaustive: each new thing a pack can lose or leave is a new item, and a
/// caller outside this crate must have a catch-all arm rather than fail to
/// build — or, worse, quietly treat an item it does not know as nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attention {
    /// A secret-looking file was not packed; moving it is the operator's job.
    SecretNotCarried {
        /// Path relative to the project root.
        path: String,
    },
    /// A credential-looking file was inside a dropped cache, and went with it.
    SecretInCache {
        /// The cache directory, relative to the project root.
        cache: String,
        /// Path of the credential, relative to the project root.
        path: String,
    },
    /// A symlink points outside the project, so it can dangle after a restore
    /// elsewhere.
    OutsideSymlink {
        /// Path of the link, relative to the project root.
        path: String,
        /// The link target as stored.
        target: String,
    },
    /// A registered worktree's checkout lives beside the project and travels in
    /// its own pack.
    WorktreePackedSeparately {
        /// Worktree name.
        name: String,
        /// Where the checkout was on the machine the pack came from.
        source_path: String,
    },
    /// This pack is itself a worktree checkout; its repository travels in
    /// another pack.
    IsWorktree {
        /// Where the repository was on the machine the pack came from.
        parent_root: String,
    },
    /// A file is in the payload, but it changed while it was being packed, so
    /// what was read of it may not be a consistent view of the file.
    ///
    /// The pack went on and the archive verifies; a consistent copy of a file
    /// that is being written to has to be made by the caller beforehand.
    ChangedDuringPack {
        /// Path relative to the project root.
        path: String,
        /// Every change found, in the order [`ChangeKind`] declares them.
        changes: Vec<ChangeKind>,
    },
    /// A path the scan meant to pack is not in the payload, because it changed
    /// or vanished before it could be read.
    DroppedDuringPack {
        /// Path relative to the project root.
        path: String,
        /// What the write found in its place.
        cause: DropCause,
    },
    /// The archive's trailer is there but cannot be understood, so what it says
    /// about paths lost while packing is unknown.
    ///
    /// Made for `inspect` and `restore`; `verify` reports the same trailer as a
    /// failed check instead.
    TrailerUnreadable {
        /// Why, in the reader's words.
        detail: String,
    },
    /// The archive could not be checked, which is neither a pass nor a failure.
    ///
    /// Only [`crate::integrity::verify_archive`] makes this item.
    Unverifiable {
        /// Why nothing could be checked.
        reason: UnverifiableReason,
    },
    /// A restored symlink whose target does not exist on this machine.
    DanglingSymlink {
        /// Path of the link, relative to the restored root.
        path: String,
        /// The link target as stored.
        target: String,
    },
    /// A worktree registered at pack time whose checkout is not on this machine.
    MissingWorktree {
        /// Worktree name.
        name: String,
    },
    /// A worktree pairing left unwired because the counterpart's place is
    /// occupied by something else.
    ConflictingWorktree {
        /// Worktree name.
        name: String,
        /// The occupied path the wiring stopped at.
        path: String,
        /// What was found there.
        found: String,
    },
    /// This pack is a worktree and its repository is not beside it here.
    MissingWorktreeParent {
        /// Where the repository was on the machine the pack came from.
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
        /// Path of the link, relative to the restored root.
        path: String,
        /// The target as the archive wrote it.
        target: String,
        /// A command that would create the link.
        command: String,
    },
    /// A worktree pointer file the selection matched and a partial restore did
    /// not write, because it names absolute paths on the machine the pack came
    /// from and a partial restore wires nothing.
    PointerNotRestored {
        /// Path relative to the restored root.
        path: String,
    },
}

/// The operation an attention list is for.
///
/// The same archive record yields different items depending on who is asking;
/// see the table in the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation<'a> {
    /// `create`: the archive that was just written (or would be).
    Create,
    /// `inspect`: an archive as it stands.
    Inspect,
    /// `verify`: an integrity check.
    Verify,
    /// `restore`: unpacking the part of the archive the selection names. Under
    /// [`Selection::All`] that is all of it.
    Restore(&'a Selection),
}

/// How an operation ended, as far as an unattended caller is concerned.
///
/// Whether [`Outcome::Attention`] is a non-zero exit code is the caller's
/// choice; this only says which of the three it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It worked and nothing needs doing.
    Success,
    /// It worked, and the attention list is not empty.
    Attention,
    /// It did not work (a failed verification). Operations that cannot work
    /// return an error instead and have no report to ask.
    Failure,
}

impl Outcome {
    /// The outcome of an operation that succeeded, from its attention list.
    ///
    /// Every report's `outcome()` goes through here, so "nothing to look at"
    /// means the same thing everywhere.
    pub fn from_attention(items: &[Attention]) -> Self {
        if items.is_empty() {
            Self::Success
        } else {
            Self::Attention
        }
    }

    /// Whether someone has to look: anything but [`Outcome::Success`].
    ///
    /// A failure needs a person as much as an item does — arguably more — so a
    /// flag named "needs attention" cannot read false beside a failed outcome.
    /// This is the one rule; every report's `needs_attention` comes from here
    /// rather than from testing its own attention list again.
    pub fn needs_attention(self) -> bool {
        self != Self::Success
    }
}

/// The attention items an archive's own record gives rise to, for one operation.
///
/// Items that depend on the trailer appear only when it was read
/// ([`TrailerState::Read`]); a head-only reader gets the head's items and
/// nothing is implied about the rest.
pub fn of_record(record: &PackRecord, op: Operation<'_>) -> Vec<Attention> {
    let head = &record.head;
    let mut items = Vec::new();

    // Which of the record's secrets and trailer items count is decided in one
    // place, [`selected_records`]; only a restore narrows it, and every other
    // operation asks for the whole record.
    let whole = Selection::All;
    let selection = match op {
        Operation::Restore(selection) => selection,
        Operation::Create | Operation::Inspect | Operation::Verify => &whole,
    };
    let selected = selected_records(record, selection);

    let secrets = |items: &mut Vec<Attention>| {
        items.extend(
            selected
                .secrets
                .iter()
                .map(|s| Attention::SecretNotCarried {
                    path: s.path.clone(),
                }),
        );
    };

    match op {
        Operation::Create | Operation::Inspect => {
            secrets(&mut items);
            for cache in &head.skipped_cache {
                items.extend(cache.secrets.iter().map(|s| Attention::SecretInCache {
                    cache: cache.path.clone(),
                    path: s.path.clone(),
                }));
            }
            items.extend(head.symlinks.iter().filter(|s| s.outside_root).map(|s| {
                Attention::OutsideSymlink {
                    path: s.path.clone(),
                    target: s.target.clone(),
                }
            }));
            items.extend(head.worktrees.iter().filter(|w| !w.included).map(|w| {
                Attention::WorktreePackedSeparately {
                    name: w.name.clone(),
                    source_path: w.source_path.clone(),
                }
            }));
            if let Some(origin) = &head.worktree_of {
                items.push(Attention::IsWorktree {
                    parent_root: origin.parent_root.clone(),
                });
            }
        }
        Operation::Restore(_) => secrets(&mut items),
        Operation::Verify => {}
    }

    match &record.trailer {
        TrailerState::Read(_) => {
            // A path whose only change is that the scan's file was replaced by
            // another is recorded but not an item. What was packed is a complete
            // read of the file that replaced it — typically an editor's
            // rename-save — so nothing is torn, and listing every such file would
            // bury the changes that matter (zero padding, a file written in
            // place) in a tree where editors are busy.
            items.extend(
                selected
                    .changed
                    .iter()
                    .filter(|c| c.changes != [ChangeKind::ReplacedSinceScan])
                    .map(|c| Attention::ChangedDuringPack {
                        path: c.path.clone(),
                        changes: c.changes.clone(),
                    }),
            );
            items.extend(
                selected
                    .dropped
                    .iter()
                    .map(|d| Attention::DroppedDuringPack {
                        path: d.path.clone(),
                        cause: d.cause.clone(),
                    }),
            );
        }
        // A trailer that is there and broken cannot be told apart from one that
        // lost paths, so an operation that reads it for those says it could not.
        // Verify judges the same trailer as a failed check, in its own words; a
        // run that has just written the trailer cannot have a broken one.
        TrailerState::Unreadable { detail } => {
            if matches!(op, Operation::Inspect | Operation::Restore(_)) {
                items.push(Attention::TrailerUnreadable {
                    detail: detail.clone(),
                });
            }
        }
        TrailerState::NotRead | TrailerState::Absent => {}
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{
        CacheRecord, KeptOverSecret, Manifest, PACK_FORMAT_VERSION, SkipRecord, SpecialKind,
        SpecialRecord, Stats, SymlinkRecord, WorktreeOrigin, WorktreeRecord,
    };
    use crate::record::TrailerSummary;
    use crate::trailer::{ChangedRecord, DroppedRecord};

    /// The whole archive, as a restore without a selection sees it.
    const ALL: &Selection = &Selection::All;

    fn skip(path: &str) -> SkipRecord {
        SkipRecord {
            path: path.to_string(),
            reason: "rule".to_string(),
        }
    }

    /// A manifest that has one of everything a manifest can record.
    fn full_manifest() -> Manifest {
        Manifest {
            format_version: PACK_FORMAT_VERSION,
            created_at: "2026-11-28T00:00:00Z".to_string(),
            source_root: "/src/proj".to_string(),
            project_name: "proj".to_string(),
            lds_version: "0.25.0".to_string(),
            digest: None,
            stats: Stats::default(),
            no_link_report_applied: vec!["shared/**".to_string()],
            kept_over_secret: vec![KeptOverSecret {
                path: ".env.example".to_string(),
                keep_pattern: ".env.example".to_string(),
                secret_pattern: ".env.*".to_string(),
            }],
            skipped_cache: vec![CacheRecord {
                path: "node_modules".to_string(),
                reason: "cache".to_string(),
                file_count: 3,
                total_bytes: 9,
                secrets: vec![skip("node_modules/.npmrc")],
            }],
            skipped_secret: vec![skip(".env")],
            skipped_noise: vec![skip(".DS_Store")],
            skipped_special: vec![SpecialRecord {
                path: "run/sock".to_string(),
                kind: SpecialKind::Socket,
            }],
            symlinks: vec![
                SymlinkRecord {
                    path: "out".to_string(),
                    target: "/elsewhere".to_string(),
                    outside_root: true,
                },
                SymlinkRecord {
                    path: "in".to_string(),
                    target: "a.txt".to_string(),
                    outside_root: false,
                },
            ],
            worktrees: vec![
                WorktreeRecord {
                    name: "beside".to_string(),
                    path: None,
                    source_path: "/src/beside".to_string(),
                    included: false,
                },
                WorktreeRecord {
                    name: "inside".to_string(),
                    path: Some(".worktrees/inside".to_string()),
                    source_path: "/src/proj/.worktrees/inside".to_string(),
                    included: true,
                },
            ],
            worktree_of: Some(WorktreeOrigin {
                name: "me".to_string(),
                admin_path: "/parent/.git/worktrees/me".to_string(),
                parent_root: "/parent".to_string(),
            }),
            command_line_rules: Default::default(),
        }
    }

    fn summary_with_drop() -> TrailerSummary {
        TrailerSummary {
            changed_during_pack: Vec::new(),
            dropped_during_pack: vec![DroppedRecord {
                path: "gone.txt".to_string(),
                cause: DropCause::Vanished,
            }],
            written: Stats::default(),
        }
    }

    fn changed_record(path: &str, changes: Vec<ChangeKind>) -> ChangedRecord {
        ChangedRecord {
            path: path.to_string(),
            changes,
        }
    }

    /// A trailer that records `changed` and nothing dropped.
    fn summary_with_changes(changed: Vec<ChangedRecord>) -> TrailerSummary {
        TrailerSummary {
            changed_during_pack: changed,
            dropped_during_pack: Vec::new(),
            written: Stats::default(),
        }
    }

    /// The item for a file that grew while it was packed.
    fn grew() -> Attention {
        Attention::ChangedDuringPack {
            path: "log.txt".to_string(),
            changes: vec![ChangeKind::Grew { truncated_bytes: 1 }],
        }
    }

    /// The record that gives rise to [`grew`].
    fn grew_record() -> ChangedRecord {
        changed_record("log.txt", vec![ChangeKind::Grew { truncated_bytes: 1 }])
    }

    /// A record with a manifest that has nothing in it, so the trailer's items
    /// are the only ones.
    fn bare_record(summary: TrailerSummary) -> PackRecord {
        PackRecord {
            head: Manifest {
                format_version: PACK_FORMAT_VERSION,
                created_at: "2026-11-28T00:00:00Z".to_string(),
                source_root: "/src/proj".to_string(),
                project_name: "proj".to_string(),
                lds_version: "0.25.0".to_string(),
                digest: None,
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
            },
            trailer: TrailerState::Read(summary),
        }
    }

    fn record(trailer: TrailerState) -> PackRecord {
        PackRecord {
            head: full_manifest(),
            trailer,
        }
    }

    fn dropped() -> Attention {
        Attention::DroppedDuringPack {
            path: "gone.txt".to_string(),
            cause: DropCause::Vanished,
        }
    }

    /// Create and inspect share one row of the table: every head item, then the
    /// trailer's. Only a worktree whose checkout is not in the payload counts,
    /// and only a link that leaves the root.
    #[test]
    fn test_create_and_inspect_list_head_items_then_dropped() {
        let expected = vec![
            Attention::SecretNotCarried {
                path: ".env".to_string(),
            },
            Attention::SecretInCache {
                cache: "node_modules".to_string(),
                path: "node_modules/.npmrc".to_string(),
            },
            Attention::OutsideSymlink {
                path: "out".to_string(),
                target: "/elsewhere".to_string(),
            },
            Attention::WorktreePackedSeparately {
                name: "beside".to_string(),
                source_path: "/src/beside".to_string(),
            },
            Attention::IsWorktree {
                parent_root: "/parent".to_string(),
            },
            dropped(),
        ];
        for op in [Operation::Create, Operation::Inspect] {
            let items = of_record(&record(TrailerState::Read(summary_with_drop())), op);
            assert_eq!(items, expected, "{op:?}");
        }
    }

    /// Each head item has its own source: removing one source removes exactly
    /// that item.
    #[test]
    fn test_each_create_item_comes_from_its_own_field() {
        let kinds = |m: Manifest| {
            of_record(
                &PackRecord {
                    head: m,
                    trailer: TrailerState::NotRead,
                },
                Operation::Create,
            )
            .len()
        };
        assert_eq!(kinds(full_manifest()), 5);

        let mut m = full_manifest();
        m.skipped_secret.clear();
        assert_eq!(kinds(m), 4);
        let mut m = full_manifest();
        m.skipped_cache.clear();
        assert_eq!(kinds(m), 4);
        let mut m = full_manifest();
        m.symlinks.clear();
        assert_eq!(kinds(m), 4);
        let mut m = full_manifest();
        m.worktrees.clear();
        assert_eq!(kinds(m), 4);
        let mut m = full_manifest();
        m.worktree_of = None;
        assert_eq!(kinds(m), 4);
    }

    /// A worktree checked in to the payload and a link that stays inside the
    /// root need nothing from the caller.
    #[test]
    fn test_included_worktree_and_inside_link_are_not_items() {
        let items = of_record(&record(TrailerState::NotRead), Operation::Create);
        assert!(!items.iter().any(|a| matches!(
            a,
            Attention::WorktreePackedSeparately { name, .. } if name == "inside"
        )));
        assert!(!items.iter().any(|a| matches!(
            a,
            Attention::OutsideSymlink { path, .. } if path == "in"
        )));
    }

    /// A verify has only the trailer's items to contribute; its own
    /// `Unverifiable` is added by the integrity check, never here.
    #[test]
    fn test_verify_gets_only_dropped() {
        let items = of_record(
            &record(TrailerState::Read(summary_with_drop())),
            Operation::Verify,
        );
        assert_eq!(items, vec![dropped()]);
        assert!(
            of_record(&record(TrailerState::Absent), Operation::Verify).is_empty(),
            "no trailer, nothing to say"
        );
    }

    /// A restore carries the secrets the pack did not carry and the trailer's
    /// items; it decides about links and worktrees itself, on this machine.
    #[test]
    fn test_restore_gets_secrets_and_dropped_only() {
        let items = of_record(
            &record(TrailerState::Read(summary_with_drop())),
            Operation::Restore(ALL),
        );
        assert_eq!(
            items,
            vec![
                Attention::SecretNotCarried {
                    path: ".env".to_string()
                },
                dropped(),
            ]
        );
    }

    /// A trailer nobody read says nothing; neither does one that is not there.
    #[test]
    fn test_unread_or_absent_trailer_contributes_no_dropped_items() {
        for state in [TrailerState::NotRead, TrailerState::Absent] {
            for op in [
                Operation::Create,
                Operation::Inspect,
                Operation::Verify,
                Operation::Restore(ALL),
            ] {
                let items = of_record(&record(state.clone()), op);
                assert!(
                    !items.iter().any(|a| matches!(
                        a,
                        Attention::DroppedDuringPack { .. } | Attention::ChangedDuringPack { .. }
                    )),
                    "{state:?} {op:?}"
                );
            }
        }
    }

    /// A file that changed while it was packed is an item for every operation,
    /// and only when the trailer was read — each operation, on its own.
    #[test]
    fn test_changed_file_is_an_item_for_every_operation() {
        let read = bare_record(summary_with_changes(vec![grew_record()]));
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            assert_eq!(of_record(&read, op), vec![grew()], "{op:?}");
        }
        // The same record seen by a reader that did not read the trailer: the
        // head says nothing about it.
        let mut head_only = read.clone();
        head_only.trailer = TrailerState::NotRead;
        for op in [Operation::Create, Operation::Inspect] {
            assert!(of_record(&head_only, op).is_empty(), "{op:?}");
        }
    }

    /// Every change a record lists is kept, in the order it was recorded, and
    /// the changed items come before the dropped ones.
    #[test]
    fn test_changed_item_keeps_all_changes_and_precedes_dropped() {
        let changes = vec![
            ChangeKind::ReplacedSinceScan,
            ChangeKind::Shrank { padded_bytes: 3 },
            ChangeKind::Replaced,
        ];
        let mut summary = summary_with_changes(vec![changed_record("db", changes.clone())]);
        summary.dropped_during_pack = summary_with_drop().dropped_during_pack;

        let items = of_record(&bare_record(summary), Operation::Create);
        assert_eq!(
            items,
            vec![
                Attention::ChangedDuringPack {
                    path: "db".to_string(),
                    changes,
                },
                dropped(),
            ]
        );
    }

    /// A second look that could not be made is something to look at, even beside
    /// `ReplacedSinceScan`: the record says the check was not made.
    #[test]
    fn test_not_rechecked_is_an_item_even_beside_replaced_since_scan() {
        let changes = vec![
            ChangeKind::ReplacedSinceScan,
            ChangeKind::NotRechecked {
                detail: "the path: denied".to_string(),
            },
        ];
        let record = bare_record(summary_with_changes(vec![changed_record(
            "saved.txt",
            changes.clone(),
        )]));
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            assert_eq!(
                of_record(&record, op),
                vec![Attention::ChangedDuringPack {
                    path: "saved.txt".to_string(),
                    changes: changes.clone(),
                }],
                "{op:?}"
            );
        }
    }

    /// A file whose only change is that the scan's file was replaced is
    /// recorded but is not something to look at: what was packed is a complete
    /// read of the file that replaced it. Any other change beside it is.
    #[test]
    fn test_replaced_since_scan_alone_is_not_an_item() {
        let only = changed_record("saved.txt", vec![ChangeKind::ReplacedSinceScan]);
        let with_more = changed_record(
            "busy.db",
            vec![
                ChangeKind::ReplacedSinceScan,
                ChangeKind::Grew { truncated_bytes: 1 },
            ],
        );
        let record = bare_record(summary_with_changes(vec![only, with_more.clone()]));
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            assert_eq!(
                of_record(&record, op),
                vec![Attention::ChangedDuringPack {
                    path: with_more.path.clone(),
                    changes: with_more.changes.clone(),
                }],
                "{op:?}"
            );
        }

        let quiet = bare_record(summary_with_changes(vec![changed_record(
            "saved.txt",
            vec![ChangeKind::ReplacedSinceScan],
        )]));
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            assert!(of_record(&quiet, op).is_empty(), "{op:?}");
            assert_eq!(
                Outcome::from_attention(&of_record(&quiet, op)),
                Outcome::Success,
                "{op:?}"
            );
        }
    }

    /// What was kept on purpose, skipped as not content, or dropped as debris is
    /// never something to act on, in any operation.
    #[test]
    fn test_kept_special_and_noise_never_appear() {
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            let items = of_record(&record(TrailerState::Read(summary_with_drop())), op);
            for item in &items {
                let paths: Vec<&str> = match item {
                    Attention::SecretNotCarried { path }
                    | Attention::SecretInCache { path, .. }
                    | Attention::OutsideSymlink { path, .. }
                    | Attention::ChangedDuringPack { path, .. }
                    | Attention::DroppedDuringPack { path, .. } => vec![path],
                    _ => Vec::new(),
                };
                for p in paths {
                    assert!(
                        ![".env.example", ".DS_Store", "run/sock"].contains(&p),
                        "{p} must not be an item ({op:?})"
                    );
                }
            }
        }
    }

    /// `Unverifiable` is not something a record can produce.
    #[test]
    fn test_of_record_never_makes_unverifiable() {
        for op in [
            Operation::Create,
            Operation::Inspect,
            Operation::Verify,
            Operation::Restore(ALL),
        ] {
            assert!(
                !of_record(&record(TrailerState::Absent), op)
                    .iter()
                    .any(|a| matches!(a, Attention::Unverifiable { .. }))
            );
        }
    }

    /// A broken trailer is something to look at for the operations that read it
    /// for what the pack lost; create has just written its own, and verify
    /// judges it as a failure rather than as an item.
    #[test]
    fn test_unreadable_trailer_is_an_item_for_inspect_and_restore_only() {
        let state = TrailerState::Unreadable {
            detail: "garbled".to_string(),
        };
        let item = Attention::TrailerUnreadable {
            detail: "garbled".to_string(),
        };
        for op in [Operation::Inspect, Operation::Restore(ALL)] {
            assert!(
                of_record(&record(state.clone()), op).contains(&item),
                "{op:?}"
            );
        }
        for op in [Operation::Create, Operation::Verify] {
            assert!(
                !of_record(&record(state.clone()), op).contains(&item),
                "{op:?}"
            );
        }
    }

    /// Nothing to look at is success; anything at all is attention.
    #[test]
    fn test_outcome_from_attention() {
        assert_eq!(Outcome::from_attention(&[]), Outcome::Success);
        assert_eq!(
            Outcome::from_attention(&[Attention::WouldRemain {
                path: "x".to_string()
            }]),
            Outcome::Attention
        );
    }

    /// Only a plain success needs nobody: a failure needs someone too.
    #[test]
    fn test_outcome_needs_attention() {
        assert!(!Outcome::Success.needs_attention());
        assert!(Outcome::Attention.needs_attention());
        assert!(Outcome::Failure.needs_attention());
    }
}

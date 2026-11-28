//! What the bin hands to callers about a pack, as typed output.
//!
//! The pack crate's report types are domain values: they carry no serde and no
//! schema, so what a caller sees is not tied to how the library names its
//! internals. This module owns the outward shape instead. The types here are
//! the single source of truth for the field list — the MCP tool returns them
//! through rmcp's `Json<T>`, so the tool's `outputSchema` is generated from
//! them and a hand-written description of keys cannot drift from what is sent.

use lds_pack::{IntegrityProblem, UnverifiableReason, VerifyOutcome, VerifyReport};
use schemars::JsonSchema;
use serde::Serialize;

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
            }),
            outcome,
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
}

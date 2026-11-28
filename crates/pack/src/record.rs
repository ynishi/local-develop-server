//! What a reader learned about an archive: the head, and how much of the rest
//! it saw.
//!
//! The manifest is the archive's first entry; the trailer is its last. A reader
//! that stops after the head knows what the manifest says and nothing about
//! what the payload turned out to contain — a file that vanished while the pack
//! ran is in the manifest's `stats` and absent from the archive, and only the
//! trailer says so. Reporting both kinds of reader through one bare `Manifest`
//! would let "the trailer said nothing" and "nobody read the trailer" read
//! the same, and a caller deciding whether an archive needs attention would take
//! the second for the first.
//!
//! [`PackRecord`] keeps them apart: every reader returns the head it read plus a
//! [`TrailerState`] that says whether the trailer was read, was not looked at,
//! is not there, or is there and broken.

use std::io::Read;

use serde::Deserialize;

use crate::manifest::{Manifest, Stats};
use crate::trailer::{ChangedRecord, DroppedRecord, MAX_TRAILER_SUMMARY_BYTES, Trailer};

/// What the trailer says, in the form a reader of an archive needs.
///
/// The stored trailer also lists every payload entry with its digest; that is
/// the integrity check's input and stays private to this crate. This is the
/// part of it that is information about the *pack run* rather than about the
/// bytes: what was lost and what changed while the pack ran.
#[derive(Debug, Clone, Deserialize)]
pub struct TrailerSummary {
    /// Files in the payload that changed while they were being packed, and how.
    ///
    /// Unlike [`Self::dropped_during_pack`] these paths *are* in the archive;
    /// what was read of them may not be a consistent view of the file.
    #[serde(default)]
    pub changed_during_pack: Vec<ChangedRecord>,
    /// Paths the scan meant to pack that were not written, and why.
    ///
    /// These have no entry in the payload and no place in the manifest's lists,
    /// so this is how an archive says that a path is absent on purpose.
    #[serde(default)]
    pub dropped_during_pack: Vec<DroppedRecord>,
    /// What actually went into the payload, as opposed to the manifest's `stats`,
    /// which are the scan's plan.
    pub written: Stats,
}

impl From<&Trailer> for TrailerSummary {
    fn from(trailer: &Trailer) -> Self {
        Self {
            changed_during_pack: trailer.changed_during_pack.clone(),
            dropped_during_pack: trailer.dropped_during_pack.clone(),
            written: trailer.written.clone(),
        }
    }
}

/// Whether, and how, the end of an archive was read.
#[derive(Debug, Clone)]
pub enum TrailerState {
    /// The trailer was read and understood.
    Read(TrailerSummary),
    /// Nobody looked: only the head of the archive was read.
    ///
    /// Nothing can be concluded from this about what the trailer holds. A
    /// reader that needs the trailer must read the whole archive.
    NotRead,
    /// The whole archive was read and it has no trailer: one written before
    /// trailers existed.
    Absent,
    /// The whole archive was read and a trailer is there, but it could not be
    /// understood: too large, not valid UTF-8, or not a trailer.
    ///
    /// Distinct from [`Self::NotRead`] and from [`Self::Absent`]: the archive
    /// *claims* to have a record of what the pack run lost, and that record is
    /// broken, so "nothing was lost" cannot be concluded. Verification judges
    /// such an archive as failed; the other readers say so as an attention item.
    Unreadable {
        /// Why, in the reader's words.
        detail: String,
    },
}

/// An archive as one reader saw it.
#[derive(Debug, Clone)]
pub struct PackRecord {
    /// The manifest from the head of the archive.
    pub head: Manifest,
    /// What the reader saw of the trailer.
    pub trailer: TrailerState,
}

/// Read a trailer entry's body, bounded, and parse only its summary.
///
/// Anything that stops the trailer from being understood is
/// [`TrailerState::Unreadable`] rather than an error: restoring or listing an
/// archive must not start failing over a record that
/// [`crate::integrity::verify_archive`] exists to judge — but it must not read as
/// a clean archive either.
pub(crate) fn read_trailer_state<R: Read>(entry: R) -> TrailerState {
    read_trailer_state_capped(entry, MAX_TRAILER_SUMMARY_BYTES)
}

/// [`read_trailer_state`] with the size cap as a parameter, so a test can reach
/// the cap without a quarter of a gibibyte of input.
///
/// Only the summary is deserialized: the stored trailer's `entries` table — the
/// bulk of it — is not part of [`TrailerSummary`], so serde skips it instead of
/// building a value for every payload path.
fn read_trailer_state_capped<R: Read>(entry: R, cap: u64) -> TrailerState {
    let mut bytes = Vec::new();
    // One byte past the limit, so an oversized trailer is detected by having
    // read it rather than by believing the declared size.
    if let Err(e) = entry.take(cap + 1).read_to_end(&mut bytes) {
        return TrailerState::Unreadable {
            detail: format!("reading the trailer: {e}"),
        };
    }
    if bytes.len() as u64 > cap {
        return TrailerState::Unreadable {
            detail: format!("larger than the {cap} byte limit"),
        };
    }
    // Takes the buffer over rather than copying it.
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => {
            return TrailerState::Unreadable {
                detail: e.to_string(),
            };
        }
    };
    match toml::from_str::<TrailerSummary>(&text) {
        Ok(summary) => TrailerState::Read(summary),
        Err(e) => TrailerState::Unreadable {
            detail: e.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::SpecialKind;
    use crate::trailer::{ChangeKind, DropCause, TrailerEntry, sha256_hex};

    fn trailer_text() -> String {
        Trailer {
            manifest_sha256: sha256_hex(b"manifest"),
            entries: vec![
                TrailerEntry::Dir {
                    path: "src".to_string(),
                },
                TrailerEntry::File {
                    path: "src/main.rs".to_string(),
                    sha256: sha256_hex(b"fn main() {}"),
                },
            ],
            written: Stats {
                file_count: 1,
                symlink_count: 0,
                total_bytes: 12,
            },
            changed_during_pack: vec![ChangedRecord {
                path: "src/main.rs".to_string(),
                changes: vec![ChangeKind::Grew { truncated_bytes: 1 }],
            }],
            dropped_during_pack: vec![
                DroppedRecord {
                    path: "gone".to_string(),
                    cause: DropCause::Vanished,
                },
                DroppedRecord {
                    path: "pipe".to_string(),
                    cause: DropCause::BecameSpecial {
                        kind: SpecialKind::Fifo,
                    },
                },
            ],
        }
        .to_toml()
        .expect("serialize")
    }

    /// The summary reader returns what the pack run recorded and has no use for
    /// the entry list: an entry it could not model does not stop it.
    #[test]
    fn test_summary_reader_ignores_entries() {
        let TrailerState::Read(summary) = read_trailer_state(trailer_text().as_bytes()) else {
            panic!("expected the trailer to be read");
        };
        assert_eq!(summary.dropped_during_pack.len(), 2);
        assert_eq!(summary.dropped_during_pack[0].path, "gone");
        assert_eq!(
            summary.changed_during_pack,
            vec![ChangedRecord {
                path: "src/main.rs".to_string(),
                changes: vec![ChangeKind::Grew { truncated_bytes: 1 }],
            }]
        );
        assert_eq!(summary.written.file_count, 1);
        assert_eq!(summary.written.total_bytes, 12);

        // An entry of a kind this build has never heard of is the entry list's
        // business, which this reader never deserializes.
        let mut text = trailer_text();
        text.push_str("\n[[entries]]\nkind = \"wormhole\"\npath = \"w\"\n");
        assert!(matches!(
            read_trailer_state(text.as_bytes()),
            TrailerState::Read(_)
        ));
    }

    /// A trailer with no dropped paths reads back with an empty list.
    #[test]
    fn test_summary_reader_defaults_dropped_to_empty() {
        let text = "manifest_sha256 = \"00\"\n\n[written]\nfile_count = 0\nsymlink_count = 0\ntotal_bytes = 0\n";
        let TrailerState::Read(summary) = read_trailer_state(text.as_bytes()) else {
            panic!("expected the trailer to be read");
        };
        assert!(summary.dropped_during_pack.is_empty());
        assert!(summary.changed_during_pack.is_empty());
    }

    /// What cannot be understood is unreadable — not absent, not clean.
    #[test]
    fn test_garbage_is_unreadable() {
        for bytes in [
            &b"this is { not toml"[..],
            &b"\xff\xfe\x00 not utf-8"[..],
            &b"manifest_sha256 = \"00\"\n"[..], // no `written`
            &b""[..],
        ] {
            assert!(
                matches!(read_trailer_state(bytes), TrailerState::Unreadable { .. }),
                "{:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    /// A trailer over the cap is unreadable, whatever it holds; one at the cap
    /// is read.
    #[test]
    fn test_over_cap_is_unreadable() {
        let text = trailer_text();
        let len = text.len() as u64;
        assert!(matches!(
            read_trailer_state_capped(text.as_bytes(), len),
            TrailerState::Read(_)
        ));
        let TrailerState::Unreadable { detail } =
            read_trailer_state_capped(text.as_bytes(), len - 1)
        else {
            panic!("expected unreadable");
        };
        assert!(detail.contains("limit"), "{detail}");
    }

    /// The summary cap is below the verification cap, as documented.
    #[test]
    fn test_summary_cap_is_smaller_than_the_verification_cap() {
        const { assert!(MAX_TRAILER_SUMMARY_BYTES < crate::trailer::MAX_TRAILER_BYTES) };
    }
}

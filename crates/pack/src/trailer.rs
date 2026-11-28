//! `pack.trailer.toml` — the integrity record at the tail of an archive.
//!
//! The manifest is the first tar entry and is written before the payload is
//! read, so it cannot say what the payload turned out to contain: a hash of a
//! file is only known once the file has been read. The trailer is the other
//! end of the archive for exactly that reason — it is written last, after every
//! payload entry, and records what was *actually* written: one entry per
//! payload path with its kind and, for files, the SHA-256 of the bytes that went
//! into the archive.
//!
//! Its position also makes it the marker that an archive is complete. tar
//! treats a clean end of stream at an entry boundary as the end of the archive,
//! so a copy cut off there reads without error; but a manifest that announces a
//! digest while no trailer follows can only have been cut short.
//!
//! This is a storage format, not a report: it is the reading side's input and
//! is never handed to a caller. Anything a caller sees about integrity is
//! [`crate::integrity::VerifyReport`].

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manifest::{SpecialKind, Stats};

/// Name of the trailer entry inside the archive.
///
/// It sits outside `payload/`, which is what keeps readers that predate it —
/// they skip every entry outside the payload — working on new archives.
pub(crate) const TRAILER_NAME: &str = "pack.trailer.toml";

/// How much trailer the reader will take into memory.
///
/// The trailer lists every payload entry, so it grows with the project, unlike
/// the manifest; a million files is a couple of hundred mebibytes. One gibibyte
/// is past any real project and still a bound: the archive being verified is
/// untrusted, and a few kilobytes of zeroes must not decide how much memory the
/// process allocates.
pub(crate) const MAX_TRAILER_BYTES: u64 = 1024 * 1024 * 1024;

/// How much trailer a reader that only wants the summary will take into memory.
///
/// Verification needs the whole trailer — every entry's digest is what it
/// checks — so it gets [`MAX_TRAILER_BYTES`]. `restore` and `inspect` want only
/// what the pack run recorded (what was written, what was dropped) and skip the
/// entry list, which is where the size is. They run on every archive that
/// arrives, often on a machine about to write a whole project to disk, so they
/// take a quarter of the memory: 256 MiB is still about a million entries' worth
/// of trailer, past any real project. A trailer over it is reported as
/// unreadable rather than silently trusted or silently skipped.
pub(crate) const MAX_TRAILER_SUMMARY_BYTES: u64 = 256 * 1024 * 1024;

/// What the writer recorded about one payload entry.
///
/// Each kind carries only the fields that mean something for it, so a record
/// can never hold a hash for a directory or a link target for a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TrailerEntry {
    /// A regular file and the digest of the bytes written for it.
    File {
        /// Path relative to the project root.
        path: String,
        /// Lowercase hex SHA-256 of the content as it entered the archive.
        sha256: String,
    },
    /// A directory.
    Dir {
        /// Path relative to the project root.
        path: String,
    },
    /// A symlink, recorded as a link and never followed.
    Symlink {
        /// Path of the link itself, relative to the project root.
        path: String,
        /// The link target as stored (lossy if it was not valid UTF-8).
        target: String,
    },
}

impl TrailerEntry {
    /// Path of the entry, relative to the project root.
    pub(crate) fn path(&self) -> &str {
        match self {
            Self::File { path, .. } | Self::Dir { path } | Self::Symlink { path, .. } => path,
        }
    }
}

/// Why a path the scan meant to pack is not in the payload.
///
/// The scan and the write are two separate looks at a live file system, and a
/// path can be something else by the time it is read. Each cause names what the
/// write found, so the path is accounted for in the same way a skipped secret
/// is: the payload is missing it, and the record says why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DropCause {
    /// The path no longer exists.
    Vanished,
    /// The path is now a socket, fifo or device.
    BecameSpecial {
        /// What it is now.
        kind: SpecialKind,
    },
    /// The path is now a symlink, where the scan saw a file or a directory.
    ///
    /// It is not followed and not packed as a link either: the manifest's
    /// record of symlinks (and which of them leave the root) was made without it.
    BecameSymlink,
    /// The path is now a directory.
    BecameDir,
    /// The path is now a regular file, where the scan saw a directory or a
    /// symlink.
    ///
    /// Packing it would mean writing a different kind of entry than the one the
    /// scan and the manifest describe, so it is recorded instead.
    BecameFile,
    /// A directory on the way to the path was replaced by something that is not
    /// a directory — typically a symlink — so the path cannot be reached from
    /// the root without leaving it.
    AncestorNotADirectory {
        /// The first component, relative to the project root, that is not a
        /// directory any more.
        ancestor: String,
    },
    /// A cause written by a newer build that this one has no name for.
    ///
    /// Never written by this build; it exists so that a trailer from a newer
    /// one still parses, instead of failing verification over a word.
    #[serde(other)]
    Other,
}

impl DropCause {
    /// A short phrase for people, as in "changed before it could be read:
    /// `path` (cause)".
    pub fn describe(&self) -> String {
        match self {
            Self::Vanished => "vanished".to_string(),
            Self::BecameSpecial { kind } => format!("became a {kind}"),
            Self::BecameSymlink => "became a symlink".to_string(),
            Self::BecameDir => "became a directory".to_string(),
            Self::BecameFile => "became a regular file".to_string(),
            Self::AncestorNotADirectory { ancestor } => {
                format!("`{ancestor}` on the way to it is no longer a directory")
            }
            Self::Other => "changed (a cause this lds has no name for)".to_string(),
        }
    }
}

/// A path the scan listed for the payload that did not make it, with the cause.
///
/// The cause is flattened into the record, so a record reads
/// `path = "a/x"`, `cause = "vanished"`, with a `kind` or `ancestor` beside it
/// only for the causes that carry one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedRecord {
    /// Path relative to the project root.
    pub path: String,
    /// What the write found in its place.
    #[serde(flatten)]
    pub cause: DropCause,
}

/// The trailer as stored.
///
/// Later additions (what changed while the pack ran) are new
/// `#[serde(default)]` fields, so a trailer without them still parses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Trailer {
    /// Lowercase hex SHA-256 of the exact bytes of the `pack.toml` text that
    /// was written as the first entry.
    ///
    /// Without it the manifest — the part `inspect` reads and acts on — could
    /// be altered while every payload hash still checked out.
    pub(crate) manifest_sha256: String,
    /// Every payload entry, in the order it was written.
    pub(crate) entries: Vec<TrailerEntry>,
    /// What was actually written, as opposed to the scan's plan in the
    /// manifest's own `stats`.
    pub(crate) written: Stats,
    /// Paths the scan meant to pack that were not written, and why.
    ///
    /// Such a path has no record in [`Self::entries`] and no entry in the
    /// archive, so verification has nothing to say about it; this list is how a
    /// reader learns that it is absent on purpose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dropped_during_pack: Vec<DroppedRecord>,
}

impl Trailer {
    /// Serialize to TOML for embedding as the archive's last entry.
    ///
    /// # Errors
    ///
    /// Returns [`toml::ser::Error`] if serialization fails, which for this
    /// schema means a bug rather than bad input.
    pub(crate) fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// Parse a trailer from TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`toml::de::Error`] if the text is not a valid trailer.
    pub(crate) fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }
}

/// Lowercase hex of a byte string.
///
/// A dozen lines rather than a dependency: it is the only encoding this crate
/// needs, and it has to match what `sha256sum` prints.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Lowercase hex SHA-256 of a byte string.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Trailer {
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
                TrailerEntry::Symlink {
                    path: "link".to_string(),
                    target: "src/main.rs".to_string(),
                },
            ],
            written: Stats {
                file_count: 1,
                symlink_count: 1,
                total_bytes: 12,
            },
            dropped_during_pack: Vec::new(),
        }
    }

    fn every_cause() -> Vec<DroppedRecord> {
        let record = |path: &str, cause| DroppedRecord {
            path: path.to_string(),
            cause,
        };
        vec![
            record("gone", DropCause::Vanished),
            record(
                "pipe",
                DropCause::BecameSpecial {
                    kind: SpecialKind::Fifo,
                },
            ),
            record("link", DropCause::BecameSymlink),
            record("dir", DropCause::BecameDir),
            record("file", DropCause::BecameFile),
            record(
                "d/x",
                DropCause::AncestorNotADirectory {
                    ancestor: "d".to_string(),
                },
            ),
        ]
    }

    /// Every drop cause survives the trailer's TOML, with its payload.
    #[test]
    fn test_dropped_records_round_trip() {
        let mut original = sample();
        original.dropped_during_pack = every_cause();

        let text = original.to_toml().expect("serialize");
        let parsed = Trailer::from_toml(&text).expect("parse");

        assert_eq!(parsed.dropped_during_pack, original.dropped_during_pack);
        assert!(
            text.contains("cause = \"became_special\"") && text.contains("kind = \"fifo\""),
            "the cause is a flat snake_case tag: {text}"
        );
        assert!(text.contains("ancestor = \"d\""), "{text}");
    }

    /// A trailer that records nothing dropped writes no such key, and one that
    /// predates the key parses with an empty list.
    #[test]
    fn test_trailer_without_dropped_records_stays_clean() {
        let text = sample().to_toml().expect("serialize");
        assert!(!text.contains("dropped_during_pack"), "{text}");
        assert!(
            Trailer::from_toml(&text)
                .expect("parse")
                .dropped_during_pack
                .is_empty()
        );
    }

    /// A cause or a special kind written by a newer build still parses, so an
    /// older lds does not call the archive's trailer unreadable over a word.
    #[test]
    fn test_unknown_cause_and_kind_from_a_newer_build_parse() {
        let mut text = sample().to_toml().expect("serialize");
        text.push_str(
            "\n[[dropped_during_pack]]\npath = \"a\"\ncause = \"became_something_new\"\n\
             \n[[dropped_during_pack]]\npath = \"b\"\ncause = \"became_special\"\nkind = \"door\"\n",
        );
        let parsed = Trailer::from_toml(&text).expect("parse");
        assert_eq!(parsed.dropped_during_pack[0].cause, DropCause::Other);
        assert_eq!(
            parsed.dropped_during_pack[1].cause,
            DropCause::BecameSpecial {
                kind: SpecialKind::Unknown
            }
        );
    }

    /// The words used in reports.
    #[test]
    fn test_drop_cause_describe() {
        let words: Vec<String> = every_cause().iter().map(|r| r.cause.describe()).collect();
        assert_eq!(
            words,
            [
                "vanished",
                "became a named pipe",
                "became a symlink",
                "became a directory",
                "became a regular file",
                "`d` on the way to it is no longer a directory",
            ]
        );
    }

    /// SHA-256 of the empty string is a published constant; matching it pins
    /// both the digest and the hex encoding.
    #[test]
    fn test_sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hex_lower(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
    }

    /// A trailer survives a serialize / parse round trip, every entry kind intact.
    #[test]
    fn test_trailer_round_trip() {
        let original = sample();
        let text = original.to_toml().expect("serialize");
        let parsed = Trailer::from_toml(&text).expect("parse");

        assert_eq!(parsed.manifest_sha256, original.manifest_sha256);
        assert_eq!(parsed.entries, original.entries);
        assert_eq!(parsed.written.file_count, 1);
        assert_eq!(parsed.written.total_bytes, 12);
        assert!(
            text.contains("kind = \"symlink\""),
            "entries are tagged by kind: {text}"
        );
    }

    /// An entry of an unknown kind is a parse error, not a silently skipped line.
    #[test]
    fn test_trailer_rejects_unknown_entry_kind() {
        let text = r#"
manifest_sha256 = "00"

[written]
file_count = 0
symlink_count = 0
total_bytes = 0

[[entries]]
kind = "fifo"
path = "p"
"#;
        assert!(Trailer::from_toml(text).is_err());
    }
}

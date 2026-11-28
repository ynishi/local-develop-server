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

use crate::manifest::Stats;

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

/// The trailer as stored.
///
/// Later additions (what changed while the pack ran, what dropped out of it)
/// are new `#[serde(default)]` fields, so a trailer without them still parses.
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
        }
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

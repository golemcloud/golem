// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::base_model::path::{CanonicalFilePath, unescape_file_path};
use crate::model::oplog::OplogIndex;
use golem_api_grpc::proto::golem::worker as proto;
use jiff::Timestamp as JiffTimestamp;

#[cfg(test)]
mod selection_tests;

pub const FILE_READ_CHUNK_SIZE: usize = 64 * 1024;

/// Rejects a noncanonical raw path before any path normalization: a relative path, an empty
/// segment, a `.` or `..` segment, a NUL, and a segment that holds a native path separator, such
/// as a backslash on Windows. No URI decoding. A file name can hold every other character, such
/// as a control character or, on POSIX, a backslash, which its escaped form names.
pub fn validate_file_read_path(path: &str) -> Result<(), FileReadError> {
    if !path.starts_with('/')
        || path.contains('\0')
        || (path != "/"
            && path[1..].split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part.contains(std::path::is_separator)
            }))
    {
        return Err(FileReadError::InvalidTarget);
    }
    Ok(())
}

/// The raw path that the escaped path `escaped` of a read or a listing names
/// ([`unescape_file_path`]), checked as a read checks it. A path that no raw path escapes to, a
/// raw path that is not UTF-8 and a raw path that a read refuses give `InvalidTarget`.
pub fn unescape_file_read_path(
    escaped: &CanonicalFilePath,
) -> Result<CanonicalFilePath, FileReadError> {
    let raw = unescape_file_path(escaped.as_abs_str())
        .and_then(|raw| String::from_utf8(raw).ok())
        .ok_or(FileReadError::InvalidTarget)?;
    validate_file_read_path(&raw)?;
    CanonicalFilePath::from_abs_str(&raw).map_err(|_| FileReadError::InvalidTarget)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileByteSelection {
    Full,
    Bounded { start: u64, end_inclusive: u64 },
    OpenEnded { start: u64 },
    Suffix { length: u64 },
    MetadataOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReadExtent {
    Selected { offset: u64, length: u64 },
    Unsatisfiable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FileReadError {
    #[error("Invalid filesystem read target")]
    InvalidTarget,
    #[error("Invalid byte selection")]
    InvalidSelection,
    #[error("Agent lifecycle operation failed")]
    Lifecycle,
    #[error("Filesystem storage operation failed")]
    Storage,
    #[error("Invalid filesystem read response")]
    InvalidResponse,
    /// The agent cannot run, and no filesystem snapshot holds its files.
    #[error(
        "The files of the agent are not reconstructible: the agent cannot run, and no filesystem snapshot holds its files"
    )]
    FilesNotReconstructible,
    /// The executor runs as many reads from filesystem snapshots as it allows. A new try can
    /// succeed.
    #[error("The executor runs as many file reads from filesystem snapshots as it allows")]
    Busy,
}

impl crate::model::error::ApiErrorDetails for FileReadError {
    fn trace_error_kind(&self) -> &'static str {
        match self {
            Self::InvalidTarget => "InvalidTarget",
            Self::InvalidSelection => "InvalidSelection",
            Self::Lifecycle => "Lifecycle",
            Self::Storage => "Storage",
            Self::InvalidResponse => "InvalidResponse",
            Self::FilesNotReconstructible => "FilesNotReconstructible",
            Self::Busy => "Busy",
        }
    }

    fn is_expected(&self) -> bool {
        matches!(
            self,
            Self::InvalidTarget
                | Self::InvalidSelection
                | Self::FilesNotReconstructible
                | Self::Busy
        )
    }

    fn take_cause(&mut self) -> Option<anyhow::Error> {
        None
    }
}

impl From<FileReadError> for proto::FileReadError {
    fn from(value: FileReadError) -> Self {
        match value {
            FileReadError::InvalidTarget => Self::InvalidTarget,
            FileReadError::InvalidSelection => Self::InvalidSelection,
            FileReadError::Lifecycle => Self::Lifecycle,
            FileReadError::Storage => Self::Storage,
            FileReadError::InvalidResponse => Self::InvalidResponse,
            FileReadError::FilesNotReconstructible => Self::FilesNotReconstructible,
            FileReadError::Busy => Self::Busy,
        }
    }
}

impl TryFrom<i32> for FileReadError {
    type Error = FileReadError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match proto::FileReadError::try_from(value) {
            Ok(proto::FileReadError::InvalidTarget) => Ok(Self::InvalidTarget),
            Ok(proto::FileReadError::InvalidSelection) => Ok(Self::InvalidSelection),
            Ok(proto::FileReadError::Lifecycle) => Ok(Self::Lifecycle),
            Ok(proto::FileReadError::Storage) => Ok(Self::Storage),
            Ok(proto::FileReadError::InvalidResponse) => Ok(Self::InvalidResponse),
            Ok(proto::FileReadError::FilesNotReconstructible) => Ok(Self::FilesNotReconstructible),
            Ok(proto::FileReadError::Busy) => Ok(Self::Busy),
            _ => Err(Self::InvalidResponse),
        }
    }
}

impl FileByteSelection {
    pub fn validate(self) -> Result<(), FileReadError> {
        if let Self::Bounded {
            start,
            end_inclusive,
        } = self
            && end_inclusive < start
        {
            return Err(FileReadError::InvalidSelection);
        }
        Ok(())
    }

    /// Resolves a selection against metadata from the opened file without allocating file bytes.
    pub fn resolve(self, total_size: u64) -> Result<FileReadExtent, FileReadError> {
        self.validate()?;
        let (offset, length) = match self {
            Self::Full => (0, total_size),
            Self::MetadataOnly => (0, 0),
            Self::Bounded {
                start,
                end_inclusive,
            } if start < total_size => {
                // Clamp before adding one so even u64::MAX endpoints cannot overflow.
                let end_exclusive = end_inclusive.min(total_size - 1) + 1;
                (start, end_exclusive - start)
            }
            Self::OpenEnded { start } if start < total_size => (start, total_size - start),
            Self::Suffix { length } if length > 0 && total_size > 0 => {
                let length = length.min(total_size);
                (total_size - length, length)
            }
            _ => return Ok(FileReadExtent::Unsatisfiable),
        };
        Ok(FileReadExtent::Selected { offset, length })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileReadMetadata {
    pub total_size: u64,
    pub selection: FileReadExtent,
    pub modified_at: Option<JiffTimestamp>,
}

impl FileReadMetadata {
    /// Checks the response against the requested selection before any bytes are accepted.
    pub fn validate_for(&self, requested: FileByteSelection) -> Result<(), FileReadError> {
        if requested.resolve(self.total_size)? != self.selection {
            return Err(FileReadError::InvalidResponse);
        }
        Ok(())
    }
}

/// Which files a read gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReadMode {
    /// The live files of a loaded agent that can run. The newest filesystem snapshot of an
    /// unloaded agent or of an agent that cannot run, as its capture saved them, without the
    /// initial files of the target revision of an update. An agent cannot run when it failed,
    /// exited or is never-live. Without a snapshot, the live files of an unloaded agent, which the
    /// read loads; an agent that cannot run gives `FilesNotReconstructible`.
    NewestSnapshot,
    /// The live files of an agent that can run, which the read loads when it is unloaded. The
    /// newest filesystem snapshot of an agent that cannot run, or `FilesNotReconstructible`
    /// without one.
    Latest,
    /// The live files, which the read loads, as a file route reads them.
    Live,
}

impl From<FileReadMode> for proto::FileReadMode {
    fn from(value: FileReadMode) -> Self {
        match value {
            FileReadMode::NewestSnapshot => Self::NewestSnapshot,
            FileReadMode::Latest => Self::Latest,
            FileReadMode::Live => Self::Live,
        }
    }
}

impl TryFrom<i32> for FileReadMode {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match proto::FileReadMode::try_from(value) {
            Ok(proto::FileReadMode::NewestSnapshot) => Ok(Self::NewestSnapshot),
            Ok(proto::FileReadMode::Latest) => Ok(Self::Latest),
            Ok(proto::FileReadMode::Live) => Ok(Self::Live),
            _ => Err(format!("Invalid file read mode: {value}")),
        }
    }
}

/// Where a read found the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReadSource {
    /// The live filesystem of the agent.
    Live,
    /// The filesystem snapshot whose record is at this oplog index.
    Snapshot { index: OplogIndex },
}

impl FileReadSource {
    /// The response header of a file read that names the source: `live` or `snapshot`.
    pub const SOURCE_HEADER: &'static str = "Golem-File-Source";
    /// The response header of a file read from a filesystem snapshot that holds the oplog index of
    /// the snapshot.
    pub const SNAPSHOT_INDEX_HEADER: &'static str = "Golem-File-Snapshot-Index";

    /// The value of [`Self::SOURCE_HEADER`], and the value of [`Self::SNAPSHOT_INDEX_HEADER`] for a
    /// snapshot.
    pub fn header_values(self) -> (&'static str, Option<u64>) {
        match self {
            Self::Live => ("live", None),
            Self::Snapshot { index } => ("snapshot", Some(index.as_u64())),
        }
    }

    /// The source that the values of [`Self::SOURCE_HEADER`] and [`Self::SNAPSHOT_INDEX_HEADER`]
    /// name.
    pub fn from_header_values(source: Option<&str>, index: Option<&str>) -> Result<Self, String> {
        match (source, index) {
            (Some("live"), None) => Ok(Self::Live),
            (Some("snapshot"), Some(index)) => index
                .parse::<u64>()
                .map(|index| Self::Snapshot {
                    index: OplogIndex::from_u64(index),
                })
                .map_err(|_| format!("Invalid {} header: {index}", Self::SNAPSHOT_INDEX_HEADER)),
            _ => Err(format!(
                "Invalid {} and {} headers",
                Self::SOURCE_HEADER,
                Self::SNAPSHOT_INDEX_HEADER
            )),
        }
    }
}

impl std::fmt::Display for FileReadSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Live => write!(f, "live"),
            Self::Snapshot { index } => write!(f, "snapshot at oplog index {index}"),
        }
    }
}

impl From<FileReadSource> for proto::FileReadSource {
    fn from(value: FileReadSource) -> Self {
        use proto::file_read_source::Source;
        Self {
            source: Some(match value {
                FileReadSource::Live => Source::Live(Default::default()),
                FileReadSource::Snapshot { index } => Source::SnapshotIndex(index.as_u64()),
            }),
        }
    }
}

impl TryFrom<proto::FileReadSource> for FileReadSource {
    type Error = FileReadError;

    fn try_from(value: proto::FileReadSource) -> Result<Self, Self::Error> {
        use proto::file_read_source::Source;
        match value.source.ok_or(FileReadError::InvalidResponse)? {
            Source::Live(_) => Ok(Self::Live),
            Source::SnapshotIndex(index) => Ok(Self::Snapshot {
                index: OplogIndex::from_u64(index),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileReadHead {
    File(FileReadMetadata),
    Absent,
    NotRegular,
    Symlink,
    PermissionDenied,
}

// Protobuf timestamps represent years 1 through 9999 and do not encode leap seconds.
fn proto_timestamp(seconds: i64, nanos: i32) -> Option<prost_types::Timestamp> {
    ((-62_135_596_800..=253_402_300_799).contains(&seconds) && (0..1_000_000_000).contains(&nanos))
        .then_some(prost_types::Timestamp { seconds, nanos })
}

impl TryFrom<proto::FileByteSelection> for FileByteSelection {
    type Error = FileReadError;

    fn try_from(value: proto::FileByteSelection) -> Result<Self, Self::Error> {
        use proto::file_byte_selection::Selection;
        let selection = match value.selection.ok_or(FileReadError::InvalidSelection)? {
            Selection::Full(_) => Self::Full,
            Selection::Bounded(range) => Self::Bounded {
                start: range.start,
                end_inclusive: range.end_inclusive,
            },
            Selection::OpenEnded(start) => Self::OpenEnded { start },
            Selection::Suffix(length) => Self::Suffix { length },
            Selection::MetadataOnly(_) => Self::MetadataOnly,
        };
        selection.validate()?;
        Ok(selection)
    }
}

impl From<FileByteSelection> for proto::FileByteSelection {
    fn from(value: FileByteSelection) -> Self {
        use proto::file_byte_selection::Selection;
        let selection = match value {
            FileByteSelection::Full => Selection::Full(Default::default()),
            FileByteSelection::Bounded {
                start,
                end_inclusive,
            } => Selection::Bounded(proto::BoundedFileByteSelection {
                start,
                end_inclusive,
            }),
            FileByteSelection::OpenEnded { start } => Selection::OpenEnded(start),
            FileByteSelection::Suffix { length } => Selection::Suffix(length),
            FileByteSelection::MetadataOnly => Selection::MetadataOnly(Default::default()),
        };
        Self {
            selection: Some(selection),
        }
    }
}

impl TryFrom<proto::FileReadHead> for FileReadHead {
    type Error = FileReadError;

    fn try_from(value: proto::FileReadHead) -> Result<Self, Self::Error> {
        use proto::file_read_head::Outcome;
        Ok(match value.outcome.ok_or(FileReadError::InvalidResponse)? {
            Outcome::File(metadata) => {
                use proto::file_read_metadata::Selection;
                let selection = match metadata.selection.ok_or(FileReadError::InvalidResponse)? {
                    Selection::Selected(range)
                        if range.offset <= metadata.total_size
                            && range.length <= metadata.total_size - range.offset =>
                    {
                        FileReadExtent::Selected {
                            offset: range.offset,
                            length: range.length,
                        }
                    }
                    Selection::Unsatisfiable(_) => FileReadExtent::Unsatisfiable,
                    _ => return Err(FileReadError::InvalidResponse),
                };
                let modified_at = metadata
                    .modified_at
                    .map(|timestamp| {
                        proto_timestamp(timestamp.seconds, timestamp.nanos)
                            .ok_or(FileReadError::InvalidResponse)?;
                        JiffTimestamp::new(timestamp.seconds, timestamp.nanos)
                            .map_err(|_| FileReadError::InvalidResponse)
                    })
                    .transpose()?;
                Self::File(FileReadMetadata {
                    total_size: metadata.total_size,
                    selection,
                    modified_at,
                })
            }
            Outcome::Absent(_) => Self::Absent,
            Outcome::NotRegular(_) => Self::NotRegular,
            Outcome::Symlink(_) => Self::Symlink,
            Outcome::PermissionDenied(_) => Self::PermissionDenied,
        })
    }
}

impl From<FileReadHead> for proto::FileReadHead {
    fn from(value: FileReadHead) -> Self {
        use proto::file_read_head::Outcome;
        let outcome = match value {
            FileReadHead::File(metadata) => {
                use proto::file_read_metadata::Selection;
                let selection = match metadata.selection {
                    FileReadExtent::Selected { offset, length } => {
                        Selection::Selected(proto::FileReadExtent { offset, length })
                    }
                    FileReadExtent::Unsatisfiable => Selection::Unsatisfiable(Default::default()),
                };
                Outcome::File(proto::FileReadMetadata {
                    total_size: metadata.total_size,
                    selection: Some(selection),
                    // An unrepresentable optional timestamp must not prevent reading the file.
                    modified_at: metadata.modified_at.and_then(|timestamp| {
                        proto_timestamp(
                            timestamp.as_nanosecond().div_euclid(1_000_000_000) as i64,
                            timestamp.as_nanosecond().rem_euclid(1_000_000_000) as i32,
                        )
                    }),
                })
            }
            FileReadHead::Absent => Outcome::Absent(Default::default()),
            FileReadHead::NotRegular => Outcome::NotRegular(Default::default()),
            FileReadHead::Symlink => Outcome::Symlink(Default::default()),
            FileReadHead::PermissionDenied => Outcome::PermissionDenied(Default::default()),
        };
        Self {
            outcome: Some(outcome),
            source: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn file_read_path_rejects_noncanonical_paths_before_normalization() {
        for path in [
            "", "relative", "//", "/a/", "/a//b", "/./a", "/a/../b", "/a/.", "/a\0b",
        ] {
            assert_eq!(
                validate_file_read_path(path),
                Err(FileReadError::InvalidTarget),
                "{path:?}"
            );
        }
    }

    #[test]
    fn file_read_path_accepts_root_and_literal_filesystem_text() {
        for path in [
            "/",
            "/public/sub/file",
            "/public/%2e%2e/%2f/$1/café+e\u{301}",
            "/a\nb/c\td",
            "/a\u{7f}\u{85}",
            "/a*b/*/**",
            "/...",
        ] {
            assert_eq!(validate_file_read_path(path), Ok(()), "{path:?}");
        }
    }

    #[test]
    fn file_read_path_rejects_a_native_separator_inside_a_segment() {
        // A snapshot read opens the raw path as a native path. On Windows a backslash separates
        // components there, so `child\secret.txt` would name a file one level below what a grant
        // on `/public/*` checked. On POSIX it is literal file name text.
        let expected = if cfg!(windows) {
            Err(FileReadError::InvalidTarget)
        } else {
            Ok(())
        };
        assert_eq!(
            validate_file_read_path("/public/child\\secret.txt"),
            expected
        );
    }
}

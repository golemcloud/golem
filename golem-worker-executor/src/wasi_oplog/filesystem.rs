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

use wasmtime_wasi::p2::FsError;
use wasmtime_wasi::p2::bindings::filesystem;
use wasmtime_wasi::p3::bindings::filesystem as p3_filesystem;

use golem_common::model::oplog::types::{
    FileSystemError, SerializableFsErrorCode, SerializableP3FileSystemError,
    SerializableP3FsErrorCode,
};

pub(crate) fn record_fs_error(
    result: Result<filesystem::types::ErrorCode, String>,
) -> FileSystemError {
    match result {
        Ok(error_code) => FileSystemError::ErrorCode(record_fs_code(error_code)),
        Err(msg) => FileSystemError::Generic(msg),
    }
}

pub(crate) fn replay_fs_error(value: FileSystemError) -> FsError {
    match value {
        FileSystemError::ErrorCode(error_code) => replay_fs_code(error_code).into(),
        FileSystemError::Generic(error) => FsError::trap(wasmtime::Error::msg(error)),
    }
}

pub(crate) fn record_p3_fs_error(
    result: Result<p3_filesystem::types::ErrorCode, String>,
) -> SerializableP3FileSystemError {
    match result {
        Ok(error_code) => SerializableP3FileSystemError::ErrorCode(record_p3_fs_code(error_code)),
        Err(msg) => SerializableP3FileSystemError::Generic(msg),
    }
}

fn record_p3_fs_code(value: p3_filesystem::types::ErrorCode) -> SerializableP3FsErrorCode {
    match value {
        p3_filesystem::types::ErrorCode::Access => SerializableP3FsErrorCode::Access,
        p3_filesystem::types::ErrorCode::Already => SerializableP3FsErrorCode::Already,
        p3_filesystem::types::ErrorCode::BadDescriptor => SerializableP3FsErrorCode::BadDescriptor,
        p3_filesystem::types::ErrorCode::Busy => SerializableP3FsErrorCode::Busy,
        p3_filesystem::types::ErrorCode::Deadlock => SerializableP3FsErrorCode::Deadlock,
        p3_filesystem::types::ErrorCode::Quota => SerializableP3FsErrorCode::Quota,
        p3_filesystem::types::ErrorCode::Exist => SerializableP3FsErrorCode::Exist,
        p3_filesystem::types::ErrorCode::FileTooLarge => SerializableP3FsErrorCode::FileTooLarge,
        p3_filesystem::types::ErrorCode::IllegalByteSequence => {
            SerializableP3FsErrorCode::IllegalByteSequence
        }
        p3_filesystem::types::ErrorCode::InProgress => SerializableP3FsErrorCode::InProgress,
        p3_filesystem::types::ErrorCode::Interrupted => SerializableP3FsErrorCode::Interrupted,
        p3_filesystem::types::ErrorCode::Invalid => SerializableP3FsErrorCode::Invalid,
        p3_filesystem::types::ErrorCode::Io => SerializableP3FsErrorCode::Io,
        p3_filesystem::types::ErrorCode::IsDirectory => SerializableP3FsErrorCode::IsDirectory,
        p3_filesystem::types::ErrorCode::Loop => SerializableP3FsErrorCode::Loop,
        p3_filesystem::types::ErrorCode::TooManyLinks => SerializableP3FsErrorCode::TooManyLinks,
        p3_filesystem::types::ErrorCode::MessageSize => SerializableP3FsErrorCode::MessageSize,
        p3_filesystem::types::ErrorCode::NameTooLong => SerializableP3FsErrorCode::NameTooLong,
        p3_filesystem::types::ErrorCode::NoDevice => SerializableP3FsErrorCode::NoDevice,
        p3_filesystem::types::ErrorCode::NoEntry => SerializableP3FsErrorCode::NoEntry,
        p3_filesystem::types::ErrorCode::NoLock => SerializableP3FsErrorCode::NoLock,
        p3_filesystem::types::ErrorCode::InsufficientMemory => {
            SerializableP3FsErrorCode::InsufficientMemory
        }
        p3_filesystem::types::ErrorCode::InsufficientSpace => {
            SerializableP3FsErrorCode::InsufficientSpace
        }
        p3_filesystem::types::ErrorCode::NotDirectory => SerializableP3FsErrorCode::NotDirectory,
        p3_filesystem::types::ErrorCode::NotEmpty => SerializableP3FsErrorCode::NotEmpty,
        p3_filesystem::types::ErrorCode::NotRecoverable => {
            SerializableP3FsErrorCode::NotRecoverable
        }
        p3_filesystem::types::ErrorCode::Unsupported => SerializableP3FsErrorCode::Unsupported,
        p3_filesystem::types::ErrorCode::NoTty => SerializableP3FsErrorCode::NoTty,
        p3_filesystem::types::ErrorCode::NoSuchDevice => SerializableP3FsErrorCode::NoSuchDevice,
        p3_filesystem::types::ErrorCode::Overflow => SerializableP3FsErrorCode::Overflow,
        p3_filesystem::types::ErrorCode::NotPermitted => SerializableP3FsErrorCode::NotPermitted,
        p3_filesystem::types::ErrorCode::Pipe => SerializableP3FsErrorCode::Pipe,
        p3_filesystem::types::ErrorCode::ReadOnly => SerializableP3FsErrorCode::ReadOnly,
        p3_filesystem::types::ErrorCode::InvalidSeek => SerializableP3FsErrorCode::InvalidSeek,
        p3_filesystem::types::ErrorCode::TextFileBusy => SerializableP3FsErrorCode::TextFileBusy,
        p3_filesystem::types::ErrorCode::CrossDevice => SerializableP3FsErrorCode::CrossDevice,
        p3_filesystem::types::ErrorCode::Other(error) => SerializableP3FsErrorCode::Other(error),
    }
}

pub(crate) fn replay_p3_fs_code(
    value: SerializableP3FsErrorCode,
) -> p3_filesystem::types::ErrorCode {
    match value {
        SerializableP3FsErrorCode::Access => p3_filesystem::types::ErrorCode::Access,
        SerializableP3FsErrorCode::Already => p3_filesystem::types::ErrorCode::Already,
        SerializableP3FsErrorCode::BadDescriptor => p3_filesystem::types::ErrorCode::BadDescriptor,
        SerializableP3FsErrorCode::Busy => p3_filesystem::types::ErrorCode::Busy,
        SerializableP3FsErrorCode::Deadlock => p3_filesystem::types::ErrorCode::Deadlock,
        SerializableP3FsErrorCode::Quota => p3_filesystem::types::ErrorCode::Quota,
        SerializableP3FsErrorCode::Exist => p3_filesystem::types::ErrorCode::Exist,
        SerializableP3FsErrorCode::FileTooLarge => p3_filesystem::types::ErrorCode::FileTooLarge,
        SerializableP3FsErrorCode::IllegalByteSequence => {
            p3_filesystem::types::ErrorCode::IllegalByteSequence
        }
        SerializableP3FsErrorCode::InProgress => p3_filesystem::types::ErrorCode::InProgress,
        SerializableP3FsErrorCode::Interrupted => p3_filesystem::types::ErrorCode::Interrupted,
        SerializableP3FsErrorCode::Invalid => p3_filesystem::types::ErrorCode::Invalid,
        SerializableP3FsErrorCode::Io => p3_filesystem::types::ErrorCode::Io,
        SerializableP3FsErrorCode::IsDirectory => p3_filesystem::types::ErrorCode::IsDirectory,
        SerializableP3FsErrorCode::Loop => p3_filesystem::types::ErrorCode::Loop,
        SerializableP3FsErrorCode::TooManyLinks => p3_filesystem::types::ErrorCode::TooManyLinks,
        SerializableP3FsErrorCode::MessageSize => p3_filesystem::types::ErrorCode::MessageSize,
        SerializableP3FsErrorCode::NameTooLong => p3_filesystem::types::ErrorCode::NameTooLong,
        SerializableP3FsErrorCode::NoDevice => p3_filesystem::types::ErrorCode::NoDevice,
        SerializableP3FsErrorCode::NoEntry => p3_filesystem::types::ErrorCode::NoEntry,
        SerializableP3FsErrorCode::NoLock => p3_filesystem::types::ErrorCode::NoLock,
        SerializableP3FsErrorCode::InsufficientMemory => {
            p3_filesystem::types::ErrorCode::InsufficientMemory
        }
        SerializableP3FsErrorCode::InsufficientSpace => {
            p3_filesystem::types::ErrorCode::InsufficientSpace
        }
        SerializableP3FsErrorCode::NotDirectory => p3_filesystem::types::ErrorCode::NotDirectory,
        SerializableP3FsErrorCode::NotEmpty => p3_filesystem::types::ErrorCode::NotEmpty,
        SerializableP3FsErrorCode::NotRecoverable => {
            p3_filesystem::types::ErrorCode::NotRecoverable
        }
        SerializableP3FsErrorCode::Unsupported => p3_filesystem::types::ErrorCode::Unsupported,
        SerializableP3FsErrorCode::NoTty => p3_filesystem::types::ErrorCode::NoTty,
        SerializableP3FsErrorCode::NoSuchDevice => p3_filesystem::types::ErrorCode::NoSuchDevice,
        SerializableP3FsErrorCode::Overflow => p3_filesystem::types::ErrorCode::Overflow,
        SerializableP3FsErrorCode::NotPermitted => p3_filesystem::types::ErrorCode::NotPermitted,
        SerializableP3FsErrorCode::Pipe => p3_filesystem::types::ErrorCode::Pipe,
        SerializableP3FsErrorCode::ReadOnly => p3_filesystem::types::ErrorCode::ReadOnly,
        SerializableP3FsErrorCode::InvalidSeek => p3_filesystem::types::ErrorCode::InvalidSeek,
        SerializableP3FsErrorCode::TextFileBusy => p3_filesystem::types::ErrorCode::TextFileBusy,
        SerializableP3FsErrorCode::CrossDevice => p3_filesystem::types::ErrorCode::CrossDevice,
        SerializableP3FsErrorCode::Other(error) => p3_filesystem::types::ErrorCode::Other(error),
    }
}

pub(crate) fn record_fs_code(code: filesystem::types::ErrorCode) -> SerializableFsErrorCode {
    match code {
        filesystem::types::ErrorCode::Access => SerializableFsErrorCode::Access,
        filesystem::types::ErrorCode::WouldBlock => SerializableFsErrorCode::WouldBlock,
        filesystem::types::ErrorCode::Already => SerializableFsErrorCode::Already,
        filesystem::types::ErrorCode::BadDescriptor => SerializableFsErrorCode::BadDescriptor,
        filesystem::types::ErrorCode::Busy => SerializableFsErrorCode::Busy,
        filesystem::types::ErrorCode::Deadlock => SerializableFsErrorCode::Deadlock,
        filesystem::types::ErrorCode::Quota => SerializableFsErrorCode::Quota,
        filesystem::types::ErrorCode::Exist => SerializableFsErrorCode::Exist,
        filesystem::types::ErrorCode::FileTooLarge => SerializableFsErrorCode::FileTooLarge,
        filesystem::types::ErrorCode::IllegalByteSequence => {
            SerializableFsErrorCode::IllegalByteSequence
        }
        filesystem::types::ErrorCode::InProgress => SerializableFsErrorCode::InProgress,
        filesystem::types::ErrorCode::Interrupted => SerializableFsErrorCode::Interrupted,
        filesystem::types::ErrorCode::Invalid => SerializableFsErrorCode::Invalid,
        filesystem::types::ErrorCode::Io => SerializableFsErrorCode::Io,
        filesystem::types::ErrorCode::IsDirectory => SerializableFsErrorCode::IsDirectory,
        filesystem::types::ErrorCode::Loop => SerializableFsErrorCode::Loop,
        filesystem::types::ErrorCode::TooManyLinks => SerializableFsErrorCode::TooManyLinks,
        filesystem::types::ErrorCode::MessageSize => SerializableFsErrorCode::MessageSize,
        filesystem::types::ErrorCode::NameTooLong => SerializableFsErrorCode::NameTooLong,
        filesystem::types::ErrorCode::NoDevice => SerializableFsErrorCode::NoDevice,
        filesystem::types::ErrorCode::NoEntry => SerializableFsErrorCode::NoEntry,
        filesystem::types::ErrorCode::NoLock => SerializableFsErrorCode::NoLock,
        filesystem::types::ErrorCode::InsufficientMemory => {
            SerializableFsErrorCode::InsufficientMemory
        }
        filesystem::types::ErrorCode::InsufficientSpace => {
            SerializableFsErrorCode::InsufficientSpace
        }
        filesystem::types::ErrorCode::NotDirectory => SerializableFsErrorCode::NotDirectory,
        filesystem::types::ErrorCode::NotEmpty => SerializableFsErrorCode::NotEmpty,
        filesystem::types::ErrorCode::NotRecoverable => SerializableFsErrorCode::NotRecoverable,
        filesystem::types::ErrorCode::Unsupported => SerializableFsErrorCode::Unsupported,
        filesystem::types::ErrorCode::NoTty => SerializableFsErrorCode::NoTty,
        filesystem::types::ErrorCode::NoSuchDevice => SerializableFsErrorCode::NoSuchDevice,
        filesystem::types::ErrorCode::Overflow => SerializableFsErrorCode::Overflow,
        filesystem::types::ErrorCode::NotPermitted => SerializableFsErrorCode::NotPermitted,
        filesystem::types::ErrorCode::Pipe => SerializableFsErrorCode::Pipe,
        filesystem::types::ErrorCode::ReadOnly => SerializableFsErrorCode::ReadOnly,
        filesystem::types::ErrorCode::InvalidSeek => SerializableFsErrorCode::InvalidSeek,
        filesystem::types::ErrorCode::TextFileBusy => SerializableFsErrorCode::TextFileBusy,
        filesystem::types::ErrorCode::CrossDevice => SerializableFsErrorCode::CrossDevice,
    }
}
pub(crate) fn replay_fs_code(code: SerializableFsErrorCode) -> filesystem::types::ErrorCode {
    match code {
        SerializableFsErrorCode::Access => filesystem::types::ErrorCode::Access,
        SerializableFsErrorCode::WouldBlock => filesystem::types::ErrorCode::WouldBlock,
        SerializableFsErrorCode::Already => filesystem::types::ErrorCode::Already,
        SerializableFsErrorCode::BadDescriptor => filesystem::types::ErrorCode::BadDescriptor,
        SerializableFsErrorCode::Busy => filesystem::types::ErrorCode::Busy,
        SerializableFsErrorCode::Deadlock => filesystem::types::ErrorCode::Deadlock,
        SerializableFsErrorCode::Quota => filesystem::types::ErrorCode::Quota,
        SerializableFsErrorCode::Exist => filesystem::types::ErrorCode::Exist,
        SerializableFsErrorCode::FileTooLarge => filesystem::types::ErrorCode::FileTooLarge,
        SerializableFsErrorCode::IllegalByteSequence => {
            filesystem::types::ErrorCode::IllegalByteSequence
        }
        SerializableFsErrorCode::InProgress => filesystem::types::ErrorCode::InProgress,
        SerializableFsErrorCode::Interrupted => filesystem::types::ErrorCode::Interrupted,
        SerializableFsErrorCode::Invalid => filesystem::types::ErrorCode::Invalid,
        SerializableFsErrorCode::Io => filesystem::types::ErrorCode::Io,
        SerializableFsErrorCode::IsDirectory => filesystem::types::ErrorCode::IsDirectory,
        SerializableFsErrorCode::Loop => filesystem::types::ErrorCode::Loop,
        SerializableFsErrorCode::TooManyLinks => filesystem::types::ErrorCode::TooManyLinks,
        SerializableFsErrorCode::MessageSize => filesystem::types::ErrorCode::MessageSize,
        SerializableFsErrorCode::NameTooLong => filesystem::types::ErrorCode::NameTooLong,
        SerializableFsErrorCode::NoDevice => filesystem::types::ErrorCode::NoDevice,
        SerializableFsErrorCode::NoEntry => filesystem::types::ErrorCode::NoEntry,
        SerializableFsErrorCode::NoLock => filesystem::types::ErrorCode::NoLock,
        SerializableFsErrorCode::InsufficientMemory => {
            filesystem::types::ErrorCode::InsufficientMemory
        }
        SerializableFsErrorCode::InsufficientSpace => {
            filesystem::types::ErrorCode::InsufficientSpace
        }
        SerializableFsErrorCode::NotDirectory => filesystem::types::ErrorCode::NotDirectory,
        SerializableFsErrorCode::NotEmpty => filesystem::types::ErrorCode::NotEmpty,
        SerializableFsErrorCode::NotRecoverable => filesystem::types::ErrorCode::NotRecoverable,
        SerializableFsErrorCode::Unsupported => filesystem::types::ErrorCode::Unsupported,
        SerializableFsErrorCode::NoTty => filesystem::types::ErrorCode::NoTty,
        SerializableFsErrorCode::NoSuchDevice => filesystem::types::ErrorCode::NoSuchDevice,
        SerializableFsErrorCode::Overflow => filesystem::types::ErrorCode::Overflow,
        SerializableFsErrorCode::NotPermitted => filesystem::types::ErrorCode::NotPermitted,
        SerializableFsErrorCode::Pipe => filesystem::types::ErrorCode::Pipe,
        SerializableFsErrorCode::ReadOnly => filesystem::types::ErrorCode::ReadOnly,
        SerializableFsErrorCode::InvalidSeek => filesystem::types::ErrorCode::InvalidSeek,
        SerializableFsErrorCode::TextFileBusy => filesystem::types::ErrorCode::TextFileBusy,
        SerializableFsErrorCode::CrossDevice => filesystem::types::ErrorCode::CrossDevice,
    }
}

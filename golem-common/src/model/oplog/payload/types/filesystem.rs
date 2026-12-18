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

use super::SerializableFsErrorCode;
use crate::schema::conversion::{FromSchemaError, SchemaBuilder, value_kind};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::SchemaType;
use crate::schema::schema_value::SchemaValue;
use desert_rust::{
    BinaryDeserializer, BinaryInput, BinaryOutput, BinarySerializer, DeserializationContext,
    SerializationContext,
};

impl BinarySerializer for SerializableFsErrorCode {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        context.write_u8(*self as u8);
        Ok(())
    }
}

impl SerializableFsErrorCode {
    fn from_tag(tag: u32) -> Option<Self> {
        Some(match tag {
            0 => SerializableFsErrorCode::Access,
            1 => SerializableFsErrorCode::WouldBlock,
            2 => SerializableFsErrorCode::Already,
            3 => SerializableFsErrorCode::BadDescriptor,
            4 => SerializableFsErrorCode::Busy,
            5 => SerializableFsErrorCode::Deadlock,
            6 => SerializableFsErrorCode::Quota,
            7 => SerializableFsErrorCode::Exist,
            8 => SerializableFsErrorCode::FileTooLarge,
            9 => SerializableFsErrorCode::IllegalByteSequence,
            10 => SerializableFsErrorCode::InProgress,
            11 => SerializableFsErrorCode::Interrupted,
            12 => SerializableFsErrorCode::Invalid,
            13 => SerializableFsErrorCode::Io,
            14 => SerializableFsErrorCode::IsDirectory,
            15 => SerializableFsErrorCode::Loop,
            16 => SerializableFsErrorCode::TooManyLinks,
            17 => SerializableFsErrorCode::MessageSize,
            18 => SerializableFsErrorCode::NameTooLong,
            19 => SerializableFsErrorCode::NoDevice,
            20 => SerializableFsErrorCode::NoEntry,
            21 => SerializableFsErrorCode::NoLock,
            22 => SerializableFsErrorCode::InsufficientMemory,
            23 => SerializableFsErrorCode::InsufficientSpace,
            24 => SerializableFsErrorCode::NotDirectory,
            25 => SerializableFsErrorCode::NotEmpty,
            26 => SerializableFsErrorCode::NotRecoverable,
            27 => SerializableFsErrorCode::Unsupported,
            28 => SerializableFsErrorCode::NoTty,
            29 => SerializableFsErrorCode::NoSuchDevice,
            30 => SerializableFsErrorCode::Overflow,
            31 => SerializableFsErrorCode::NotPermitted,
            32 => SerializableFsErrorCode::Pipe,
            33 => SerializableFsErrorCode::ReadOnly,
            34 => SerializableFsErrorCode::InvalidSeek,
            35 => SerializableFsErrorCode::TextFileBusy,
            36 => SerializableFsErrorCode::CrossDevice,
            _ => return None,
        })
    }
}

impl BinaryDeserializer for SerializableFsErrorCode {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        let tag = context.read_u8()?;
        Self::from_tag(tag.into()).ok_or_else(|| {
            desert_rust::Error::DeserializationFailure(format!(
                "Invalid tag for SerializableFsErrorCode: {tag}"
            ))
        })
    }
}

impl crate::schema::conversion::IntoSchema for SerializableFsErrorCode {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.SerializableFsErrorCode")
    }
    fn register_in(_b: &mut SchemaBuilder) -> SchemaType {
        SchemaType::r#enum(vec![
            "access".to_string(),
            "would-block".to_string(),
            "already".to_string(),
            "bad-descriptor".to_string(),
            "busy".to_string(),
            "deadlock".to_string(),
            "quota".to_string(),
            "exist".to_string(),
            "file-too-large".to_string(),
            "illegal-byte-sequence".to_string(),
            "in-progress".to_string(),
            "interrupted".to_string(),
            "invalid".to_string(),
            "io".to_string(),
            "is-directory".to_string(),
            "loop".to_string(),
            "too-many-links".to_string(),
            "message-size".to_string(),
            "name-too-long".to_string(),
            "no-device".to_string(),
            "no-entry".to_string(),
            "no-lock".to_string(),
            "insufficient-memory".to_string(),
            "insufficient-space".to_string(),
            "not-directory".to_string(),
            "not-empty".to_string(),
            "not-recoverable".to_string(),
            "unsupported".to_string(),
            "no-tty".to_string(),
            "no-such-device".to_string(),
            "overflow".to_string(),
            "not-permitted".to_string(),
            "pipe".to_string(),
            "read-only".to_string(),
            "invalid-seek".to_string(),
            "text-file-busy".to_string(),
            "cross-device".to_string(),
        ])
    }
    fn to_value(&self) -> SchemaValue {
        SchemaValue::Enum { case: *self as u32 }
    }
}

impl crate::schema::conversion::FromSchema for SerializableFsErrorCode {
    fn from_value(v: &SchemaValue) -> Result<Self, FromSchemaError> {
        let case = match v {
            SchemaValue::Enum { case } => *case,
            other => {
                return Err(FromSchemaError::shape_mismatch(
                    "enum",
                    value_kind(other),
                    "SerializableFsErrorCode",
                ));
            }
        };
        Self::from_tag(case)
            .ok_or_else(|| FromSchemaError::out_of_range(case, 37, "SerializableFsErrorCode"))
    }
}

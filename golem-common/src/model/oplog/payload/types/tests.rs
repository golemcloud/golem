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

use super::SerializableHttpMethod;
use crate::schema::conversion::{FromSchema, IntoSchema, SchemaBuilder};
use crate::schema::metadata::TypeId;
use crate::schema::{SchemaType, SchemaValue};
use desert_rust::{BinaryDeserializer, BinarySerializer, deserialize, serialize_to_byte_vec};
use test_r::test;

fn check_error_codes<T>(id: &str, cases: &[(T, &str)])
where
    T: BinarySerializer + BinaryDeserializer + IntoSchema + FromSchema + std::fmt::Debug + Eq,
{
    assert_eq!(T::type_id(), TypeId::new(id));
    assert_eq!(
        T::register_in(&mut SchemaBuilder::new()),
        SchemaType::r#enum(cases.iter().map(|(_, name)| name.to_string()).collect())
    );
    for (index, (code, _)) in cases.iter().enumerate() {
        let bytes = [index as u8];
        let value = SchemaValue::Enum { case: index as u32 };
        assert_eq!(serialize_to_byte_vec(code).unwrap(), bytes);
        assert_eq!(&deserialize::<T>(&bytes).unwrap(), code);
        assert_eq!(code.to_value(), value);
        assert_eq!(&T::from_value(&value).unwrap(), code);
    }
    assert!(deserialize::<T>(&[cases.len() as u8]).is_err());
    assert!(
        T::from_value(&SchemaValue::Enum {
            case: cases.len() as u32
        })
        .is_err()
    );
    assert!(T::from_value(&SchemaValue::Enum { case: 256 }).is_err());
}

#[test]
fn filesystem_error_code_tags_and_schema() {
    use super::SerializableFsErrorCode::*;
    check_error_codes(
        "golem_common.model.oplog.payload.SerializableFsErrorCode",
        &[
            (Access, "access"),
            (WouldBlock, "would-block"),
            (Already, "already"),
            (BadDescriptor, "bad-descriptor"),
            (Busy, "busy"),
            (Deadlock, "deadlock"),
            (Quota, "quota"),
            (Exist, "exist"),
            (FileTooLarge, "file-too-large"),
            (IllegalByteSequence, "illegal-byte-sequence"),
            (InProgress, "in-progress"),
            (Interrupted, "interrupted"),
            (Invalid, "invalid"),
            (Io, "io"),
            (IsDirectory, "is-directory"),
            (Loop, "loop"),
            (TooManyLinks, "too-many-links"),
            (MessageSize, "message-size"),
            (NameTooLong, "name-too-long"),
            (NoDevice, "no-device"),
            (NoEntry, "no-entry"),
            (NoLock, "no-lock"),
            (InsufficientMemory, "insufficient-memory"),
            (InsufficientSpace, "insufficient-space"),
            (NotDirectory, "not-directory"),
            (NotEmpty, "not-empty"),
            (NotRecoverable, "not-recoverable"),
            (Unsupported, "unsupported"),
            (NoTty, "no-tty"),
            (NoSuchDevice, "no-such-device"),
            (Overflow, "overflow"),
            (NotPermitted, "not-permitted"),
            (Pipe, "pipe"),
            (ReadOnly, "read-only"),
            (InvalidSeek, "invalid-seek"),
            (TextFileBusy, "text-file-busy"),
            (CrossDevice, "cross-device"),
        ],
    );
}

#[test]
fn socket_error_code_tags_and_schema() {
    use super::SerializableSocketErrorCode::*;
    check_error_codes(
        "golem_common.model.oplog.payload.SerializableSocketErrorCode",
        &[
            (Unknown, "unknown"),
            (AccessDenied, "access-denied"),
            (NotSupported, "not-supported"),
            (InvalidArgument, "invalid-argument"),
            (OutOfMemory, "out-of-memory"),
            (Timeout, "timeout"),
            (ConcurrencyConflict, "concurrency-conflict"),
            (NotInProgress, "not-in-progress"),
            (WouldBlock, "would-block"),
            (InvalidState, "invalid-state"),
            (NewSocketLimit, "new-socket-limit"),
            (AddressNotBindable, "address-not-bindable"),
            (AddressInUse, "address-in-use"),
            (RemoteUnreachable, "remote-unreachable"),
            (ConnectionRefused, "connection-refused"),
            (ConnectionReset, "connection-reset"),
            (ConnectionAborted, "connection-aborted"),
            (DatagramTooLarge, "datagram-too-large"),
            (NameUnresolvable, "name-unresolvable"),
            (TemporaryResolverFailure, "temporary-resolver-failure"),
            (PermanentResolverFailure, "permanent-resolver-failure"),
        ],
    );
}

#[cfg(test)]
mod serializable_http_method_tests {
    use test_r::test;

    use super::*;

    #[test]
    fn test_serializable_method_to_http() {
        assert_eq!(
            ::http::Method::try_from(&SerializableHttpMethod::Get).unwrap(),
            ::http::Method::GET
        );
        assert_eq!(
            ::http::Method::try_from(&SerializableHttpMethod::Post).unwrap(),
            ::http::Method::POST
        );
        assert_eq!(
            ::http::Method::try_from(&SerializableHttpMethod::Other("PURGE".to_string())).unwrap(),
            ::http::Method::from_bytes(b"PURGE").unwrap()
        );
    }
}

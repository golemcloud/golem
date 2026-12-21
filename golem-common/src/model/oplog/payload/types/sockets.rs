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

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use super::{SerializableIpAddress, SerializableSocketErrorCode};
use crate::schema::conversion::{FromSchemaError, SchemaBuilder, value_kind};
use crate::schema::metadata::TypeId;
use crate::schema::schema_type::SchemaType;
use crate::schema::schema_value::SchemaValue;
use desert_rust::{
    BinaryDeserializer, BinaryInput, BinaryOutput, BinarySerializer, DeserializationContext,
    SerializationContext,
};
impl BinarySerializer for SerializableSocketErrorCode {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        context.write_u8(*self as u8);
        Ok(())
    }
}

impl SerializableSocketErrorCode {
    fn from_tag(tag: u32) -> Option<Self> {
        Some(match tag {
            0 => SerializableSocketErrorCode::Unknown,
            1 => SerializableSocketErrorCode::AccessDenied,
            2 => SerializableSocketErrorCode::NotSupported,
            3 => SerializableSocketErrorCode::InvalidArgument,
            4 => SerializableSocketErrorCode::OutOfMemory,
            5 => SerializableSocketErrorCode::Timeout,
            6 => SerializableSocketErrorCode::ConcurrencyConflict,
            7 => SerializableSocketErrorCode::NotInProgress,
            8 => SerializableSocketErrorCode::WouldBlock,
            9 => SerializableSocketErrorCode::InvalidState,
            10 => SerializableSocketErrorCode::NewSocketLimit,
            11 => SerializableSocketErrorCode::AddressNotBindable,
            12 => SerializableSocketErrorCode::AddressInUse,
            13 => SerializableSocketErrorCode::RemoteUnreachable,
            14 => SerializableSocketErrorCode::ConnectionRefused,
            15 => SerializableSocketErrorCode::ConnectionReset,
            16 => SerializableSocketErrorCode::ConnectionAborted,
            17 => SerializableSocketErrorCode::DatagramTooLarge,
            18 => SerializableSocketErrorCode::NameUnresolvable,
            19 => SerializableSocketErrorCode::TemporaryResolverFailure,
            20 => SerializableSocketErrorCode::PermanentResolverFailure,
            _ => return None,
        })
    }
}

impl BinaryDeserializer for SerializableSocketErrorCode {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        let tag = context.read_u8()?;
        Self::from_tag(tag.into()).ok_or_else(|| {
            desert_rust::Error::DeserializationFailure(format!(
                "Invalid tag for SerializableSocketErrorCode: {tag}"
            ))
        })
    }
}

impl crate::schema::conversion::IntoSchema for SerializableSocketErrorCode {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.SerializableSocketErrorCode")
    }
    fn register_in(_b: &mut SchemaBuilder) -> SchemaType {
        SchemaType::r#enum(vec![
            "unknown".to_string(),
            "access-denied".to_string(),
            "not-supported".to_string(),
            "invalid-argument".to_string(),
            "out-of-memory".to_string(),
            "timeout".to_string(),
            "concurrency-conflict".to_string(),
            "not-in-progress".to_string(),
            "would-block".to_string(),
            "invalid-state".to_string(),
            "new-socket-limit".to_string(),
            "address-not-bindable".to_string(),
            "address-in-use".to_string(),
            "remote-unreachable".to_string(),
            "connection-refused".to_string(),
            "connection-reset".to_string(),
            "connection-aborted".to_string(),
            "datagram-too-large".to_string(),
            "name-unresolvable".to_string(),
            "temporary-resolver-failure".to_string(),
            "permanent-resolver-failure".to_string(),
        ])
    }
    fn to_value(&self) -> SchemaValue {
        SchemaValue::Enum { case: *self as u32 }
    }
}

impl crate::schema::conversion::FromSchema for SerializableSocketErrorCode {
    fn from_value(v: &SchemaValue) -> Result<Self, FromSchemaError> {
        let case = match v {
            SchemaValue::Enum { case } => *case,
            other => {
                return Err(FromSchemaError::shape_mismatch(
                    "enum",
                    value_kind(other),
                    "SerializableSocketErrorCode",
                ));
            }
        };
        Self::from_tag(case)
            .ok_or_else(|| FromSchemaError::out_of_range(case, 21, "SerializableSocketErrorCode"))
    }
}

// Schema-native representation mirroring the legacy schema
// above: the address rendered as a string.
impl crate::schema::conversion::IntoSchema for SerializableIpAddress {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.model.oplog.payload.SerializableIpAddress")
    }
    fn register_in(_b: &mut SchemaBuilder) -> SchemaType {
        SchemaType::string()
    }
    fn to_value(&self) -> SchemaValue {
        let addr = match self {
            SerializableIpAddress::IPv4 { address } => IpAddr::V4((*address).into()),
            SerializableIpAddress::IPv6 { address } => IpAddr::V6((*address).into()),
        };
        SchemaValue::String(addr.to_string())
    }
}

impl crate::schema::conversion::FromSchema for SerializableIpAddress {
    fn from_value(v: &SchemaValue) -> Result<Self, FromSchemaError> {
        match v {
            SchemaValue::String(s) => {
                let ipaddr =
                    IpAddr::from_str(s).map_err(|err| FromSchemaError::custom(err.to_string()))?;
                match ipaddr {
                    IpAddr::V4(addr) => Ok(SerializableIpAddress::IPv4 {
                        address: addr.octets(),
                    }),
                    IpAddr::V6(addr) => Ok(SerializableIpAddress::IPv6 {
                        address: addr.segments(),
                    }),
                }
            }
            other => Err(FromSchemaError::shape_mismatch(
                "string",
                value_kind(other),
                "SerializableIpAddress",
            )),
        }
    }
}

impl From<IpAddr> for SerializableIpAddress {
    fn from(value: IpAddr) -> Self {
        match value {
            IpAddr::V4(addr) => SerializableIpAddress::IPv4 {
                address: addr.octets(),
            },
            IpAddr::V6(addr) => SerializableIpAddress::IPv6 {
                address: addr.segments(),
            },
        }
    }
}

impl From<SerializableIpAddress> for IpAddr {
    fn from(value: SerializableIpAddress) -> Self {
        match value {
            SerializableIpAddress::IPv4 { address } => IpAddr::V4(Ipv4Addr::from(address)),
            SerializableIpAddress::IPv6 { address } => IpAddr::V6(Ipv6Addr::from(address)),
        }
    }
}

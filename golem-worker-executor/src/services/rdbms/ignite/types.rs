// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::super::record_keeps_decimal;
use bigdecimal::BigDecimal;

use golem_common::model::oplog::payload::types::SerializableDbValue;
use golem_common::model::oplog::types::{
    SerializableDbColumn, SerializableDbColumnType, SerializableDbColumnTypeNode,
    SerializableDbValueNode,
};
use std::fmt::Display;
use uuid::Uuid;

// ── Column ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbColumn {
    pub ordinal: usize,
    pub name: String,
}

impl DbColumn {
    pub fn new(ordinal: usize, name: String) -> Self {
        Self { ordinal, name }
    }
}

impl Display for DbColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl From<DbColumn> for SerializableDbColumn {
    fn from(value: DbColumn) -> Self {
        SerializableDbColumn {
            ordinal: value.ordinal as u64,
            name: value.name,
            db_type: SerializableDbColumnType {
                nodes: vec![SerializableDbColumnTypeNode::Text],
            },
            db_type_name: String::new(),
        }
    }
}

impl TryFrom<SerializableDbColumn> for DbColumn {
    type Error = String;

    fn try_from(value: SerializableDbColumn) -> Result<Self, Self::Error> {
        Ok(DbColumn {
            ordinal: value.ordinal as usize,
            name: value.name,
        })
    }
}

// ── Value ─────────────────────────────────────────────────────────────────────

/// Service-layer representation of Apache Ignite value types.
/// Maps 1-to-1 to `ignite_client::IgniteValue`.
#[derive(Clone, Debug, PartialEq)]
pub enum DbValue {
    Null,
    Boolean(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    /// 16-bit Unicode code unit (Java `char`).
    Char(u16),
    String(String),
    Uuid(Uuid),
    /// Days since Unix epoch (UTC midnight), stored as ms in the wire format.
    Date(i64),
    /// (milliseconds since epoch, sub-millisecond nanoseconds 0..999_999).
    Timestamp(i64, i32),
    /// Milliseconds since midnight.
    Time(i64),
    Decimal(BigDecimal),
    ByteArray(Vec<u8>),
}

const DAY_MILLISECONDS: i64 = 86_400_000;

fn date_from_milliseconds(milliseconds: i64) -> Result<jiff::civil::Date, jiff::Error> {
    let days = jiff::Span::new().try_days(milliseconds.div_euclid(DAY_MILLISECONDS))?;
    jiff::civil::date(1970, 1, 1).checked_add(days)
}

impl DbValue {
    pub fn type_name(&self) -> &'static str {
        match self {
            DbValue::Null => "NULL",
            DbValue::Boolean(_) => "BOOLEAN",
            DbValue::Byte(_) => "TINYINT",
            DbValue::Short(_) => "SMALLINT",
            DbValue::Int(_) => "INT",
            DbValue::Long(_) => "BIGINT",
            DbValue::Float(_) => "FLOAT",
            DbValue::Double(_) => "DOUBLE",
            DbValue::Char(_) => "CHAR",
            DbValue::String(_) => "VARCHAR",
            DbValue::Uuid(_) => "UUID",
            DbValue::Date(_) => "DATE",
            DbValue::Timestamp(..) => "TIMESTAMP",
            DbValue::Time(_) => "TIME",
            DbValue::Decimal(_) => "DECIMAL",
            DbValue::ByteArray(_) => "BINARY",
        }
    }

    /// See [`RdbmsType::record_keeps`](crate::services::rdbms::RdbmsType::record_keeps).
    pub(super) fn is_kept_by_record(&self) -> bool {
        match self {
            DbValue::Null
            | DbValue::Boolean(_)
            | DbValue::Byte(_)
            | DbValue::Short(_)
            | DbValue::Int(_)
            | DbValue::Long(_)
            | DbValue::Float(_)
            | DbValue::Double(_)
            | DbValue::String(_)
            | DbValue::Uuid(_)
            | DbValue::ByteArray(_) => true,
            // The record has a character, which a surrogate is not.
            DbValue::Char(unit) => char::from_u32(u32::from(*unit)).is_some(),
            // The record has a civil date.
            DbValue::Date(ms) => {
                ms.rem_euclid(DAY_MILLISECONDS) == 0 && date_from_milliseconds(*ms).is_ok()
            }
            // The record has one instant, whose milliseconds take up all but the last six digits.
            DbValue::Timestamp(ms, nanos) => {
                (0..1_000_000).contains(nanos) && jiff::Timestamp::from_millisecond(*ms).is_ok()
            }
            // The record has a time of day.
            DbValue::Time(ms) => (0..DAY_MILLISECONDS).contains(ms),
            DbValue::Decimal(v) => record_keeps_decimal(v),
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        if let DbValue::Boolean(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_byte(&self) -> Option<i8> {
        if let DbValue::Byte(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_short(&self) -> Option<i16> {
        if let DbValue::Short(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_int(&self) -> Option<i32> {
        if let DbValue::Int(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_long(&self) -> Option<i64> {
        if let DbValue::Long(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_float(&self) -> Option<f32> {
        if let DbValue::Float(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_double(&self) -> Option<f64> {
        if let DbValue::Double(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_char(&self) -> Option<u16> {
        if let DbValue::Char(v) = self {
            Some(*v)
        } else {
            None
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        if let DbValue::String(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn as_uuid(&self) -> Option<&Uuid> {
        if let DbValue::Uuid(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn as_date_ms(&self) -> Option<i64> {
        if let DbValue::Date(ms) = self {
            Some(*ms)
        } else {
            None
        }
    }
    pub fn as_timestamp(&self) -> Option<(i64, i32)> {
        if let DbValue::Timestamp(ms, ns) = self {
            Some((*ms, *ns))
        } else {
            None
        }
    }
    pub fn as_time_ms(&self) -> Option<i64> {
        if let DbValue::Time(ms) = self {
            Some(*ms)
        } else {
            None
        }
    }
    pub fn as_decimal(&self) -> Option<&BigDecimal> {
        if let DbValue::Decimal(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn as_bytes(&self) -> Option<&[u8]> {
        if let DbValue::ByteArray(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, DbValue::Null)
    }
}

impl Display for DbValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbValue::Null => write!(f, "NULL"),
            DbValue::Boolean(v) => write!(f, "{v}"),
            DbValue::Byte(v) => write!(f, "{v}"),
            DbValue::Short(v) => write!(f, "{v}"),
            DbValue::Int(v) => write!(f, "{v}"),
            DbValue::Long(v) => write!(f, "{v}"),
            DbValue::Float(v) => write!(f, "{v}"),
            DbValue::Double(v) => write!(f, "{v}"),
            DbValue::Char(v) => write!(f, "{}", char::from_u32(*v as u32).unwrap_or('\u{FFFD}')),
            DbValue::String(v) => write!(f, "{v}"),
            DbValue::Uuid(v) => write!(f, "{v}"),
            DbValue::Date(ms) => {
                let date = date_from_milliseconds(*ms).unwrap_or_default();
                write!(f, "{date}")
            }
            DbValue::Timestamp(ms, ns) => write!(f, "{ms}ms+{ns}ns"),
            DbValue::Time(v) => write!(f, "{v}ms"),
            DbValue::Decimal(v) => write!(f, "{v}"),
            DbValue::ByteArray(v) => write!(f, "bytes({})", v.len()),
        }
    }
}

// ── Serialization: DbValue ↔ SerializableDbValue ──────────────────────────────

impl From<DbValue> for SerializableDbValue {
    fn from(value: DbValue) -> Self {
        let node = match value {
            DbValue::Null => SerializableDbValueNode::Null,
            DbValue::Boolean(v) => SerializableDbValueNode::Boolean(v),
            DbValue::Byte(v) => SerializableDbValueNode::Tinyint(v),
            DbValue::Short(v) => SerializableDbValueNode::Smallint(v),
            DbValue::Int(v) => SerializableDbValueNode::Int(v),
            DbValue::Long(v) => SerializableDbValueNode::Bigint(v),
            DbValue::Float(v) => SerializableDbValueNode::Float(v),
            DbValue::Double(v) => SerializableDbValueNode::Double(v),
            DbValue::Char(v) => {
                let ch = char::from_u32(v as u32).unwrap_or('\u{FFFD}');
                SerializableDbValueNode::Varchar(ch.to_string())
            }
            DbValue::String(v) => SerializableDbValueNode::Text(v),
            DbValue::Uuid(v) => SerializableDbValueNode::Uuid(v),
            DbValue::Date(ms) => {
                let date = date_from_milliseconds(ms).unwrap_or_default();
                SerializableDbValueNode::Date(date)
            }
            DbValue::Timestamp(ms, nanos) => {
                let dt = jiff::Timestamp::from_millisecond(ms).unwrap_or_default();
                // Combine ms-level dt with sub-ms nanos
                let dt_with_ns = dt + jiff::SignedDuration::from_nanos(nanos as i64);
                SerializableDbValueNode::Timestamptz(dt_with_ns)
            }
            DbValue::Time(ms) => {
                let total_nanos = ms as u64 * 1_000_000;
                let h = (total_nanos / 3_600_000_000_000) as u32;
                let m = ((total_nanos % 3_600_000_000_000) / 60_000_000_000) as u32;
                let s = ((total_nanos % 60_000_000_000) / 1_000_000_000) as u32;
                let ns = (total_nanos % 1_000_000_000) as u32;
                SerializableDbValueNode::Time(
                    jiff::civil::Time::new((h) as i8, (m) as i8, (s) as i8, (ns) as i32)
                        .unwrap_or_default(),
                )
            }
            DbValue::Decimal(v) => SerializableDbValueNode::Decimal(v),
            DbValue::ByteArray(v) => SerializableDbValueNode::Bytea(v),
        };
        SerializableDbValue { nodes: vec![node] }
    }
}

impl TryFrom<SerializableDbValue> for DbValue {
    type Error = String;

    fn try_from(value: SerializableDbValue) -> Result<Self, Self::Error> {
        let node = value
            .nodes
            .into_iter()
            .next()
            .ok_or_else(|| "empty SerializableDbValue".to_string())?;
        let v = match node {
            SerializableDbValueNode::Null => DbValue::Null,
            SerializableDbValueNode::Boolean(v) => DbValue::Boolean(v),
            SerializableDbValueNode::Tinyint(v) => DbValue::Byte(v),
            SerializableDbValueNode::Smallint(v) => DbValue::Short(v),
            SerializableDbValueNode::Int(v) | SerializableDbValueNode::Mediumint(v) => {
                DbValue::Int(v)
            }
            SerializableDbValueNode::Bigint(v) => DbValue::Long(v),
            SerializableDbValueNode::Float(v) => DbValue::Float(v),
            SerializableDbValueNode::Double(v) => DbValue::Double(v),
            SerializableDbValueNode::Varchar(v) => {
                // Stored as single-char string; recover the u16 value
                let ch = v.chars().next().unwrap_or('\u{FFFD}');
                DbValue::Char(ch as u16)
            }
            SerializableDbValueNode::Text(v)
            | SerializableDbValueNode::Bpchar(v)
            | SerializableDbValueNode::Tinytext(v)
            | SerializableDbValueNode::Mediumtext(v)
            | SerializableDbValueNode::Longtext(v) => DbValue::String(v),
            SerializableDbValueNode::Uuid(v) => DbValue::Uuid(v),
            SerializableDbValueNode::Date(v) => {
                let days = (v - jiff::civil::date(1970, 1, 1)).get_days();
                DbValue::Date(i64::from(days) * DAY_MILLISECONDS)
            }
            SerializableDbValueNode::Timestamp(v) => {
                let ms = jiff::tz::TimeZone::UTC
                    .to_timestamp(v)
                    .expect("UTC civil timestamp must be representable")
                    .as_nanosecond()
                    .div_euclid(1_000_000) as i64;
                DbValue::Timestamp(ms, 0)
            }
            SerializableDbValueNode::Timestamptz(v) => {
                let ms = v.as_nanosecond().div_euclid(1_000_000) as i64;
                let nanos = (v.as_nanosecond() - i128::from(ms) * 1_000_000) as i32;
                DbValue::Timestamp(ms, nanos)
            }
            SerializableDbValueNode::Time(v) => {
                let ns = (i64::from(v.hour()) * 3_600
                    + i64::from(v.minute()) * 60
                    + i64::from(v.second()))
                    * 1_000_000_000
                    + i64::from(v.subsec_nanosecond());
                let ms = ns / 1_000_000;
                DbValue::Time(ms)
            }
            SerializableDbValueNode::Decimal(v) => DbValue::Decimal(v),
            SerializableDbValueNode::Bytea(v)
            | SerializableDbValueNode::Binary(v)
            | SerializableDbValueNode::Varbinary(v)
            | SerializableDbValueNode::Blob(v)
            | SerializableDbValueNode::Tinyblob(v)
            | SerializableDbValueNode::Mediumblob(v)
            | SerializableDbValueNode::Longblob(v) => DbValue::ByteArray(v),
            other => {
                return Err(format!(
                    "unsupported SerializableDbValueNode for Ignite: {other:?}"
                ));
            }
        };
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn date_serialization_preserves_civil_dates() {
        for (date, milliseconds) in [
            (jiff::civil::date(9999, 12, 31), 253_402_214_400_000),
            (jiff::civil::date(2024, 2, 29), 1_709_164_800_000),
            (jiff::civil::date(1970, 1, 1), 0),
            (jiff::civil::date(1969, 12, 31), -86_400_000),
        ] {
            let value = DbValue::Date(milliseconds);
            assert_eq!(value.to_string(), date.to_string());
            let serialized = SerializableDbValue::from(value.clone());
            assert_eq!(serialized.nodes, vec![SerializableDbValueNode::Date(date)]);
            assert_eq!(DbValue::try_from(serialized).unwrap(), value);
            assert_eq!(
                DbValue::try_from(SerializableDbValue {
                    nodes: vec![SerializableDbValueNode::Date(date)],
                })
                .unwrap(),
                value
            );
        }

        let serialized = SerializableDbValue::from(DbValue::Date(-1));
        assert_eq!(
            serialized.nodes,
            vec![SerializableDbValueNode::Date(jiff::civil::date(
                1969, 12, 31
            ))]
        );
    }
}

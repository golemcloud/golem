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

use super::RdbmsRequest;
use crate::services::rdbms::RdbmsType;
use crate::services::rdbms::ignite::{IgniteType, types as ignite};
use crate::services::rdbms::mysql::{MysqlType, types as mysql};
use crate::services::rdbms::postgres::{PostgresType, types as postgres};
use bigdecimal::BigDecimal;
use bit_vec::BitVec;
use golem_common::model::oplog::payload::types::{
    SerializableDbValue, SparseVec, TimeTz, ValuesRange,
};
use golem_common::serialization::{deserialize, serialize};
use half::f16;
use jiff::civil::{Date, DateTime, Time};
use mac_address::MacAddress;
use std::collections::HashSet;
use std::fmt::Debug;
use std::mem::{Discriminant, discriminant};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Bound;
use test_r::test;

const DAY: i64 = 86_400_000;

fn assert_kept<T: RdbmsType + 'static>(params: impl IntoIterator<Item = T::DbValue>) {
    for param in params {
        assert!(
            RdbmsRequest::<T>::keeps_params(std::slice::from_ref(&param)),
            "{param:?} is kept"
        );
    }
}

fn assert_altered<T: RdbmsType + 'static>(params: impl IntoIterator<Item = T::DbValue>) {
    for param in params {
        assert!(
            !RdbmsRequest::<T>::keeps_params(std::slice::from_ref(&param)),
            "{param:?} is altered"
        );
    }
}

fn decimal(value: &str) -> BigDecimal {
    value.parse().unwrap()
}

#[test]
fn an_ignite_value_that_its_record_cannot_express_is_altered() {
    use ignite::DbValue::*;
    assert_altered::<IgniteType>([
        // A surrogate.
        Char(0xD800),
        // Not at midnight.
        Date(-1),
        Date(DAY + 1),
        // Outside the years of a civil date.
        Date(i64::MAX),
        // More than a millisecond.
        Timestamp(0, 1_000_000),
        // Not a time of a day.
        Time(DAY),
        Decimal(decimal("1E+3")),
    ]);
    assert_kept::<IgniteType>([
        Null,
        Char(u16::from(b'Z')),
        Char(0x20AC),
        Date(-DAY),
        Date(19_000 * DAY),
        Timestamp(-1, 999_999),
        Time(DAY - 1),
        Decimal(decimal("1.50")),
        Float(f32::NAN),
        Double(f64::NAN),
        Double(-0.0),
    ]);
}

#[test]
fn one_altered_parameter_is_enough() {
    let params = [ignite::DbValue::Int(1), ignite::DbValue::Char(0xD800)];
    assert!(RdbmsRequest::<IgniteType>::keeps_params(&params[..1]));
    assert!(!RdbmsRequest::<IgniteType>::keeps_params(&params));
}

#[test]
fn a_bit_string_keeps_its_length_only_in_whole_bytes() {
    let bits = |length| BitVec::from_elem(length, true);
    let nested = |length| {
        postgres::DbValue::Array(vec![postgres::DbValue::Domain(Box::new(
            postgres::Domain::new("flags".to_string(), postgres::DbValue::Varbit(bits(length))),
        ))])
    };
    assert_altered::<PostgresType>([postgres::DbValue::Bit(bits(3)), nested(9)]);
    assert_kept::<PostgresType>([postgres::DbValue::Bit(bits(8)), nested(16)]);
    assert_altered::<MysqlType>([mysql::DbValue::Bit(bits(3))]);
    assert_kept::<MysqlType>([mysql::DbValue::Bit(bits(8))]);
}

#[test]
fn postgres_and_mysql_keep_not_a_number_and_the_bounds_of_dates_and_times() {
    let nan = f16::NAN;
    assert_kept::<PostgresType>([
        postgres::DbValue::Float4(f32::NAN),
        postgres::DbValue::Array(vec![postgres::DbValue::Float8(f64::NAN)]),
        postgres::DbValue::Halfvec(vec![nan]),
        postgres::DbValue::Date(Date::MIN),
        postgres::DbValue::Time(Time::MAX),
        postgres::DbValue::Timestamp(DateTime::MAX),
        postgres::DbValue::Timestamptz(jiff::Timestamp::MIN),
    ]);
    assert_kept::<MysqlType>([
        mysql::DbValue::Double(f64::NAN),
        mysql::DbValue::Date(Date::MAX),
        mysql::DbValue::Datetime(jiff::Timestamp::MAX),
        mysql::DbValue::Timestamp(jiff::Timestamp::MIN),
        mysql::DbValue::Enumeration("one".to_string()),
    ]);
    assert_altered::<PostgresType>([postgres::DbValue::Numeric(decimal("1E+3"))]);
    assert_altered::<MysqlType>([mysql::DbValue::Decimal(decimal("1E+3"))]);
}

/// The bits of the floats in a value. `Debug` shows each NaN alike.
trait FloatBits {
    fn float_bits(&self) -> Vec<u64>;
}

fn bits_of(values: &[f32]) -> Vec<u64> {
    values.iter().map(|v| u64::from(v.to_bits())).collect()
}

impl FloatBits for ignite::DbValue {
    fn float_bits(&self) -> Vec<u64> {
        match self {
            Self::Float(v) => bits_of(&[*v]),
            Self::Double(v) => vec![v.to_bits()],
            _ => Vec::new(),
        }
    }
}

impl FloatBits for mysql::DbValue {
    fn float_bits(&self) -> Vec<u64> {
        match self {
            Self::Float(v) => bits_of(&[*v]),
            Self::Double(v) => vec![v.to_bits()],
            _ => Vec::new(),
        }
    }
}

impl FloatBits for postgres::DbValue {
    fn float_bits(&self) -> Vec<u64> {
        let all = |values: &[Self]| values.iter().flat_map(Self::float_bits).collect();
        match self {
            Self::Float4(v) => bits_of(&[*v]),
            Self::Float8(v) => vec![v.to_bits()],
            Self::Vector(v) => bits_of(v),
            Self::Halfvec(v) => v.iter().map(|v| u64::from(v.to_bits())).collect(),
            Self::Sparsevec(v) => bits_of(&v.values),
            Self::Array(v) => all(v),
            Self::Composite(v) => all(&v.values),
            Self::Domain(v) => v.value.float_bits(),
            Self::Range(v) => [&v.value.start, &v.value.end]
                .into_iter()
                .filter_map(|bound| match bound {
                    Bound::Included(value) | Bound::Excluded(value) => Some(value),
                    Bound::Unbounded => None,
                })
                .flat_map(Self::float_bits)
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Whether the codec of the oplog gives `value` back with the same text and the same bits.
fn round_trips<V>(value: &V) -> bool
where
    V: Clone + Debug + FloatBits + Into<SerializableDbValue>,
    V: TryFrom<SerializableDbValue, Error = String>,
{
    let recorded: SerializableDbValue = value.clone().into();
    let read = serialize(&recorded)
        .and_then(|bytes| deserialize::<SerializableDbValue>(&bytes))
        .and_then(V::try_from);
    read.is_ok_and(|read| {
        format!("{read:?}") == format!("{value:?}") && read.float_bits() == value.float_bits()
    })
}

/// Checks each value against the codec, and that `values` has all `kinds` kinds of values.
fn assert_as_the_codec<T: RdbmsType + 'static>(values: &[T::DbValue], kinds: usize)
where
    T::DbValue: FloatBits,
{
    for value in values {
        assert_eq!(T::record_keeps(value), round_trips(value), "{value:?}");
    }
    let seen: HashSet<Discriminant<T::DbValue>> = values.iter().map(discriminant).collect();
    assert_eq!(seen.len(), kinds, "a sample of each kind of value");
}

/// Quiet and signaling patterns, with both signs and with a payload.
fn nan_patterns() -> (Vec<f32>, Vec<f64>) {
    (
        [
            0x7FC0_0000,
            0xFFC0_0000,
            0x7FC0_1234,
            0x7F80_0001,
            0xFFBF_FFFF,
        ]
        .map(f32::from_bits)
        .to_vec(),
        [
            0x7FF8_0000_0000_0000,
            0xFFF8_0000_0000_0000,
            0x7FF8_0000_0000_1234,
            0x7FF0_0000_0000_0001,
            0xFFF7_FFFF_FFFF_FFFF,
        ]
        .map(f64::from_bits)
        .to_vec(),
    )
}

fn decimals() -> Vec<BigDecimal> {
    [
        "0",
        "0.000",
        "-1.50",
        "1E+3",
        "-7E+1",
        "1E+100",
        "0E+5",
        "1E-7",
        "1.50E-20",
        "0E-30",
        "12345678901234567890123456789012345678901234567890.0",
    ]
    .map(decimal)
    .to_vec()
}

fn bit_strings() -> Vec<BitVec> {
    [0, 1, 7, 8, 9, 31, 32, 33, 64]
        .map(|length| BitVec::from_fn(length, |bit| bit % 3 == 0))
        .to_vec()
}

#[test]
fn the_check_of_ignite_values_agrees_with_the_codec() {
    use ignite::DbValue::*;
    let (floats, doubles) = nan_patterns();
    let mut values = vec![
        Null,
        Boolean(true),
        Byte(i8::MIN),
        Short(i16::MIN),
        Int(i32::MIN),
        Long(i64::MIN),
        Float(-0.0),
        Double(f64::MIN_POSITIVE),
        String("a\0\u{FFFD}".to_string()),
        Uuid(uuid::Uuid::from_u128(7)),
        ByteArray(vec![0, 255]),
    ];
    values.extend((0..=u16::MAX).map(Char));
    values.extend(floats.into_iter().map(Float));
    values.extend(doubles.into_iter().map(Double));
    values.extend(decimals().into_iter().map(Decimal));
    let days = |date: jiff::civil::Date| {
        i64::from((date - jiff::civil::date(1970, 1, 1)).get_days()) * DAY
    };
    let first_day = days(jiff::civil::Date::MIN);
    let last_day = days(jiff::civil::Date::MAX);
    for ms in [0, 1, -1, DAY, -DAY, DAY - 1, 1 - DAY, first_day, last_day] {
        values.push(Date(ms));
    }
    values.extend([first_day - DAY, last_day + DAY, i64::MIN, i64::MAX].map(Date));
    values.extend([0, 1, DAY - 1, DAY, DAY + 1].map(Time));
    let last_ms = jiff::Timestamp::MAX.as_millisecond();
    let first_ms = jiff::Timestamp::MIN.as_millisecond();
    for ms in [
        0,
        1,
        -1,
        1_709_164_800_123,
        first_ms,
        last_ms,
        i64::MIN,
        i64::MAX,
    ] {
        values.extend([0, 1, 999_999].map(|nanos| Timestamp(ms, nanos)));
    }
    values.extend([-1, 1_000_000, i32::MIN, i32::MAX].map(|nanos| Timestamp(0, nanos)));
    assert_as_the_codec::<IgniteType>(&values, 16);
}

#[test]
fn the_check_of_mysql_values_agrees_with_the_codec() {
    use mysql::DbValue::*;
    let text = || "a\0\u{FFFD}".to_string();
    let bytes = || vec![0, 255];
    let (floats, doubles) = nan_patterns();
    let mut values = vec![
        Boolean(true),
        Tinyint(i8::MIN),
        Smallint(i16::MIN),
        Mediumint(i32::MIN),
        Int(i32::MIN),
        Bigint(i64::MIN),
        TinyintUnsigned(u8::MAX),
        SmallintUnsigned(u16::MAX),
        MediumintUnsigned(u32::MAX),
        IntUnsigned(u32::MAX),
        BigintUnsigned(u64::MAX),
        Date(jiff::civil::Date::MIN),
        Date(jiff::civil::Date::MAX),
        Datetime(jiff::Timestamp::MIN),
        Timestamp(jiff::Timestamp::MAX),
        Time(jiff::civil::Time::MAX),
        Year(u16::MAX),
        Fixchar(text()),
        Varchar(text()),
        Tinytext(text()),
        Text(text()),
        Mediumtext(text()),
        Longtext(text()),
        Binary(bytes()),
        Varbinary(bytes()),
        Tinyblob(bytes()),
        Blob(bytes()),
        Mediumblob(bytes()),
        Longblob(bytes()),
        Enumeration(text()),
        Set(text()),
        Json(text()),
        Null,
    ];
    values.extend(floats.into_iter().map(Float));
    values.extend(doubles.into_iter().map(Double));
    values.extend(decimals().into_iter().map(Decimal));
    values.extend(bit_strings().into_iter().map(Bit));
    assert_as_the_codec::<MysqlType>(&values, 36);
}

fn range<T: Clone>(value: T) -> ValuesRange<T> {
    ValuesRange {
        start: Bound::Included(value.clone()),
        end: Bound::Excluded(value),
    }
}

#[test]
fn the_check_of_postgres_values_agrees_with_the_codec() {
    use postgres::DbValue::*;
    let text = || "a\0\u{FFFD}".to_string();
    let (floats, doubles) = nan_patterns();
    let mut values = vec![
        Character(i8::MIN),
        Int2(i16::MIN),
        Int4(i32::MIN),
        Int8(i64::MIN),
        Boolean(true),
        Timestamp(DateTime::MIN),
        Timestamptz(jiff::Timestamp::MIN),
        Date(jiff::civil::Date::MIN),
        Time(jiff::civil::Time::MAX),
        Timetz(TimeTz {
            time: jiff::civil::Time::MAX,
            offset: i32::MIN,
        }),
        Interval(golem_common::model::oplog::payload::types::Interval {
            months: i32::MIN,
            days: i32::MAX,
            microseconds: i64::MIN,
        }),
        Text(text()),
        Varchar(text()),
        Bpchar(text()),
        Bytea(vec![0, 255]),
        Json(text()),
        Jsonb(text()),
        Jsonpath(text()),
        Xml(text()),
        Uuid(uuid::Uuid::from_u128(7)),
        Inet(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 255))),
        Cidr(IpAddr::V6(Ipv6Addr::from(u128::MAX - 1))),
        Macaddr(MacAddress::new([0, 1, 2, 253, 254, 255])),
        Int4range(range(i32::MIN)),
        Int8range(range(i64::MIN)),
        Tsrange(range(DateTime::MAX)),
        Tstzrange(range(jiff::Timestamp::MAX)),
        Daterange(ValuesRange {
            start: Bound::Unbounded,
            end: Bound::Included(jiff::civil::Date::MAX),
        }),
        Money(i64::MIN),
        Oid(u32::MAX),
        Enumeration(golem_common::model::oplog::payload::types::Enumeration {
            name: text(),
            value: text(),
        }),
        Null,
        Vector(floats.clone()),
        Sparsevec(SparseVec {
            dim: 9,
            indices: vec![0, 8],
            values: floats.clone(),
        }),
        Halfvec(Vec::new()),
        Array(Vec::new()),
    ];
    values.extend((0..=u16::MAX).map(|bits| Halfvec(vec![f16::ONE, f16::from_bits(bits)])));
    values.extend(floats.into_iter().map(Float4));
    values.extend(doubles.into_iter().map(Float8));
    values.extend(decimals().into_iter().map(Numeric));
    values.extend(decimals().into_iter().map(|v| Numrange(range(v))));
    values.extend(bit_strings().into_iter().map(Bit));
    values.extend(bit_strings().into_iter().map(Varbit));
    let leaves = [
        Int4(1),
        Float8(f64::NAN),
        Varbit(BitVec::from_elem(3, true)),
        Varbit(BitVec::from_elem(8, true)),
        Numeric(decimal("1E+3")),
        Halfvec(vec![f16::from_bits(0x7C01)]),
    ];
    for leaf in leaves {
        let array = Array(vec![Int4(1), leaf.clone()]);
        values.extend([
            array.clone(),
            Array(vec![array.clone()]),
            Domain(Box::new(postgres::Domain::new(text(), leaf.clone()))),
            Composite(postgres::Composite::new(text(), vec![Null, array])),
            Range(Box::new(postgres::Range::new(
                text(),
                ValuesRange {
                    start: Bound::Unbounded,
                    end: Bound::Excluded(leaf.clone()),
                },
            ))),
            Range(Box::new(postgres::Range::new(text(), range(leaf)))),
        ]);
    }
    assert_as_the_codec::<PostgresType>(&values, 45);
}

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

pub use crate::base_model::oplog::OplogCursor;
use crate::model::invocation_context::AttributeValue;
use crate::model::oplog::DurableFunctionType;
use golem_schema::Empty;

pub use crate::base_model::oplog::public_types::*;

impl From<DurableFunctionType> for PublicDurableFunctionType {
    fn from(function_type: DurableFunctionType) -> Self {
        match function_type {
            DurableFunctionType::ReadLocal => PublicDurableFunctionType::ReadLocal(Empty {}),
            DurableFunctionType::WriteLocal => PublicDurableFunctionType::WriteLocal(Empty {}),
            DurableFunctionType::ReadRemote => PublicDurableFunctionType::ReadRemote(Empty {}),
            DurableFunctionType::WriteRemote => PublicDurableFunctionType::WriteRemote(Empty {}),
        }
    }
}

impl From<AttributeValue> for PublicAttributeValue {
    fn from(value: AttributeValue) -> Self {
        match value {
            AttributeValue::String(value) => {
                PublicAttributeValue::String(StringAttributeValue { value })
            }
        }
    }
}

/// Parses the string form of `Display` with the cursor's `FromStr`, which the CLI also uses.
impl poem_openapi::types::ParseFromParameter for OplogCursor {
    fn parse_from_parameter(value: &str) -> poem_openapi::types::ParseResult<Self> {
        value.parse::<OplogCursor>().map_err(Into::into)
    }
}

/// Parses the string form `<index>-<revision>` of `Display`.
impl poem_openapi::types::ParseFromParameter for OplogRevisionScan {
    fn parse_from_parameter(value: &str) -> poem_openapi::types::ParseResult<Self> {
        value.parse::<OplogRevisionScan>().map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::{OplogCursor, OplogRevisionScan};
    use crate::base_model::OplogIndex;
    use crate::model::AgentFingerprint;
    use crate::model::component::ComponentRevision;
    use poem_openapi::types::ParseFromParameter;
    use test_r::test;

    #[test]
    fn an_oplog_cursor_round_trips_through_its_string_form() {
        let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(7));
        for query in [None, Some(""), Some("G1002 AND NOT pending")] {
            let cursor = OplogCursor {
                next_oplog_index: 120,
                current_component_revision: 3,
                query_hash: OplogCursor::query_hash(fingerprint, query),
            };
            let parsed = OplogCursor::parse_from_parameter(&cursor.to_string()).unwrap();
            assert_eq!(parsed, cursor);
        }
    }

    /// The hash stays the same across processes and releases: it is the SHA-256 of the
    /// fingerprint, a marker byte and the query, cut to 8 bytes. It differs for another
    /// incarnation, and for a read without a query and a search of the empty query.
    #[test]
    fn the_query_hash_names_the_incarnation_and_the_query() {
        let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(7));
        let other = AgentFingerprint(uuid::Uuid::from_u128(8));
        assert_eq!(
            OplogCursor::query_hash(fingerprint, None),
            "57448aae680a3831"
        );
        assert_eq!(
            OplogCursor::query_hash(fingerprint, Some("")),
            "55040b8052f1966b"
        );
        assert_ne!(
            OplogCursor::query_hash(fingerprint, None),
            OplogCursor::query_hash(fingerprint, Some(""))
        );
        assert_ne!(
            OplogCursor::query_hash(fingerprint, Some("needle")),
            OplogCursor::query_hash(other, Some("needle"))
        );
    }

    #[test]
    fn an_oplog_cursor_without_a_valid_query_hash_is_invalid() {
        for invalid in [
            "120-3",
            "120-3-e3b0",
            "120-3-E3B0C44298FC1C14",
            "120-3-e3b0c44298fc1c14-1",
        ] {
            assert!(
                OplogCursor::parse_from_parameter(invalid).is_err(),
                "{invalid} must be refused"
            );
        }
    }

    #[test]
    fn a_revision_scan_round_trips_through_its_string_form() {
        let scan = OplogRevisionScan {
            next_oplog_index: OplogIndex::from_u64(120),
            component_revision: ComponentRevision::new(3).unwrap(),
        };
        assert_eq!(scan.to_string(), "120-3");
        assert_eq!(
            OplogRevisionScan::parse_from_parameter("120-3").unwrap(),
            scan
        );
        for invalid in ["120", "120-", "-3", "120-3-1", "x-3"] {
            assert!(
                OplogRevisionScan::parse_from_parameter(invalid).is_err(),
                "{invalid} must be refused"
            );
        }
    }
}

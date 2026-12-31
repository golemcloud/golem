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

use super::extensions::deserialize_oplog_payload;
use super::{
    Oplog, OplogOps, OplogPayloadDownloadError, OplogReadError, OplogReadSource, OplogService,
    OplogServiceOps, RawOplogPayloadDownloadError, UnreadableOplog,
};
use crate::durable_host::durable_session::strip_streams;
use async_trait::async_trait;
use desert_rust::BinaryCodec;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{
    FinishedResult, OplogEntry, OplogPayload, PayloadId, RawOplogPayload, ReturnedValue,
    ToolResultContract,
};
use golem_common::model::tool::RecordedToolInvocationOutput;
use golem_common::model::{
    AgentId, AgentInvocationResult, InvocationId, OplogIndex, OwnedAgentId,
    RecordedInvocationResult,
};
use golem_common::schema::stream::SchemaValueStream;
use golem_common::schema::streaming::{
    decode_recursive_stream_value, encode_recursive_stream_value,
};
use golem_common::schema::{FromSchema, IntoSchema};
use prost::Message;
use std::fmt::Debug;
use std::sync::Arc;

#[async_trait]
pub trait InvocationResultReader: Sync {
    async fn read(
        &self,
        permit: &crate::services::oplog::ReadPermit,
        index: OplogIndex,
    ) -> anyhow::Result<OplogEntry>;

    async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
        &self,
        payload: OplogPayload<T>,
    ) -> anyhow::Result<T>;

    /// The stored bytes of the external payload `payload_id`.
    async fn download_bytes(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError>;
}

#[async_trait]
impl InvocationResultReader for Arc<dyn Oplog> {
    async fn read(
        &self,
        permit: &crate::services::oplog::ReadPermit,
        index: OplogIndex,
    ) -> anyhow::Result<OplogEntry> {
        Oplog::read(self.as_ref(), permit, index)
            .await
            .map_err(Into::into)
    }

    async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
        &self,
        payload: OplogPayload<T>,
    ) -> anyhow::Result<T> {
        self.download_payload_classified(payload)
            .await
            .map_err(anyhow::Error::new)
    }

    async fn download_bytes(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.download_raw_payload_classified(payload_id, md5_hash)
            .await
    }
}

#[async_trait]
impl InvocationResultReader for (&dyn OplogService, &OwnedAgentId, AgentMode) {
    async fn read(
        &self,
        permit: &crate::services::oplog::ReadPermit,
        index: OplogIndex,
    ) -> anyhow::Result<OplogEntry> {
        self.0
            .read_exact(permit, self.1, self.2, index, 1)
            .await?
            .remove(&index)
            .ok_or_else(|| anyhow::anyhow!("missing invocation return {index}"))
    }

    async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
        &self,
        payload: OplogPayload<T>,
    ) -> anyhow::Result<T> {
        self.0
            .download_payload(self.1, self.2, payload)
            .await
            .map_err(Into::into)
    }

    async fn download_bytes(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        self.0
            .download_raw_payload_classified(self.1, self.2, payload_id, md5_hash)
            .await
    }
}

/// Validates a reference without downloading the value it names.
pub async fn read_invocation_returned(
    reader: &impl InvocationResultReader,
    terminal: OplogIndex,
    invocation_id: InvocationId,
    index: OplogIndex,
) -> anyhow::Result<OplogPayload<ReturnedValue>> {
    anyhow::ensure!(
        index < terminal,
        "invocation result at {terminal} refers to non-earlier entry {index}"
    );
    invocation_return_payload(
        invocation_id,
        index,
        Some(reader.read(&super::ReadPermit(()), index).await?),
    )
}

pub fn invocation_return_payload(
    invocation_id: InvocationId,
    index: OplogIndex,
    entry: Option<OplogEntry>,
) -> anyhow::Result<OplogPayload<ReturnedValue>> {
    let Some(OplogEntry::AgentInvocationReturned {
        invocation_id: recorded_id,
        result,
        ..
    }) = entry
    else {
        anyhow::bail!("invocation result reference {index} is not AgentInvocationReturned");
    };
    anyhow::ensure!(
        recorded_id == invocation_id,
        "invocation result reference {index} names another invocation"
    );
    Ok(result)
}

/// The read error of a failed resolution of the result of the terminal at `terminal` in the oplog
/// of `agent_id`. A failed read keeps its class: a read of the referenced entry gives its own
/// error, and a payload that did not download names the entry at `payload`. Any other failure,
/// such as an invalid reference, is corrupt history at `terminal`.
pub fn unreadable_invocation_result(
    agent_id: &AgentId,
    terminal: OplogIndex,
    payload: OplogIndex,
    error: anyhow::Error,
) -> UnreadableOplog {
    let error = match error.downcast::<UnreadableOplog>() {
        Ok(error) => return error,
        Err(error) => error,
    };
    match error.downcast::<OplogPayloadDownloadError>() {
        Ok(error) => UnreadableOplog::of_payload(agent_id, "invocation result", payload, error),
        Err(error) => UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("invocation result"),
                format!("invalid invocation result at oplog index {terminal}: {error}"),
            ),
        ),
    }
}

/// Resolves the one authoritative value of a completed invocation. A reference must name an
/// earlier return of the same invocation, never another value or another kind of oplog entry.
/// `tool_contract` is the contract that the terminal names.
pub async fn resolve_finished_result(
    reader: &impl InvocationResultReader,
    agent_id: &AgentId,
    terminal: OplogIndex,
    invocation_id: InvocationId,
    result: FinishedResult,
    tool_contract: Option<OplogIndex>,
) -> anyhow::Result<AgentInvocationResult> {
    match result {
        FinishedResult::Payload(value) => {
            let result = reader.download(value).await?;
            Ok(restore_finished_payload(reader, agent_id, terminal, result, tool_contract).await?)
        }
        FinishedResult::Returned(index) => {
            let result = read_invocation_returned(reader, terminal, invocation_id, index).await?;
            decode_returned_value(index, reader.download(result).await?)
        }
    }
}

/// Reads the contract at `index` that the entry at `user` in the oplog of `agent_id` names. The
/// entry holds a tool value without its schema, so `None` is corrupt history as well. A
/// failed read keeps its class. Any other failure is corrupt history at `user`. The current
/// declaration of the tool never replaces a contract that does not read.
pub async fn read_tool_result_contract(
    reader: &impl InvocationResultReader,
    agent_id: &AgentId,
    user: OplogIndex,
    index: Option<OplogIndex>,
) -> Result<ToolResultContract, UnreadableOplog> {
    const WHAT: &str = "tool result contract";
    let corrupt = |detail: String| {
        UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other(WHAT),
                format!("invalid {WHAT} at oplog index {user}: {detail}"),
            ),
        )
    };
    let index = index.ok_or_else(|| corrupt("the entry names no contract".to_string()))?;
    if index >= user {
        return Err(corrupt(format!(
            "reference {index} does not precede its user"
        )));
    }
    let entry = reader
        .read(&super::ReadPermit(()), index)
        .await
        .map_err(|error| match error.downcast::<UnreadableOplog>() {
            Ok(error) => error,
            Err(error) => corrupt(error.to_string()),
        })?;
    let OplogEntry::ToolResultContract {
        digest, contract, ..
    } = entry
    else {
        return Err(corrupt(format!(
            "reference {index} is not ToolResultContract"
        )));
    };
    let bytes = match contract.try_into_raw().map_err(corrupt)? {
        RawOplogPayload::SerializedInline(bytes) => bytes,
        RawOplogPayload::External {
            payload_id,
            md5_hash,
        } => reader
            .download_bytes(payload_id, md5_hash)
            .await
            .map_err(|error| UnreadableOplog::of_payload(agent_id, WHAT, index, error.into()))?,
    };
    if ToolResultContract::digest_of(&bytes) != digest {
        return Err(corrupt(format!(
            "the contract at {index} does not match its digest"
        )));
    }
    deserialize_oplog_payload(bytes).await.map_err(|error| {
        UnreadableOplog::of_payload(
            agent_id,
            WHAT,
            index,
            OplogPayloadDownloadError::Corrupt(error),
        )
    })
}

/// The typed form of `result`, which the `AgentInvocationFinished` at `terminal` in the oplog of
/// `agent_id` holds. `tool_contract` is the contract that the entry names.
pub async fn restore_finished_payload(
    reader: &impl InvocationResultReader,
    agent_id: &AgentId,
    terminal: OplogIndex,
    result: RecordedInvocationResult,
    tool_contract: Option<OplogIndex>,
) -> Result<AgentInvocationResult, UnreadableOplog> {
    let declared = if result.has_declared_schema() {
        read_tool_result_contract(reader, agent_id, terminal, tool_contract)
            .await?
            .result
    } else {
        None
    };
    result.into_result(declared).map_err(|error| {
        UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("invocation result"),
                format!("invalid invocation result at oplog index {terminal}: {error}"),
            ),
        )
    })
}

/// The encoded `ToolInvocationOutput` of `recorded`, the encoded `RecordedToolInvocationOutput`
/// that the session entry at `user` in the oplog of `agent_id` holds. Each stream keeps its handle
/// index. `tool_contract` is the contract that the entry names.
pub async fn restore_session_tool_output(
    reader: &impl InvocationResultReader,
    agent_id: &AgentId,
    user: OplogIndex,
    recorded: &[u8],
    tool_contract: Option<OplogIndex>,
) -> Result<Vec<u8>, UnreadableOplog> {
    // A decoder text can hold a stored value, so the error names only the entry.
    let corrupt = || {
        UnreadableOplog::new(
            agent_id,
            OplogReadError::corruption(
                OplogReadSource::Other("durable invocation result"),
                format!(
                    "invalid durable invocation result at oplog index {user}: the tool output \
                     does not decode"
                ),
            ),
        )
    };
    let value =
        golem_schema::proto::golem::schema::SchemaValue::decode(recorded).map_err(|_| corrupt())?;
    let value = decode_recursive_stream_value(value, |handle, _| {
        Ok(SchemaValueStream::from_host_endpoint(handle))
    })
    .map_err(|_| corrupt())?;
    let output = RecordedToolInvocationOutput::from_value(&value).map_err(|_| corrupt())?;
    let declared = if output.has_declared_schema() {
        read_tool_result_contract(reader, agent_id, user, tool_contract)
            .await?
            .result
    } else {
        None
    };
    let output = output.into_output(declared).map_err(|_| corrupt())?;
    let value = encode_recursive_stream_value(&output.to_value(), |stream, _| {
        stream.with_host_endpoint::<u64, _>(|handle| *handle)
    })
    .map_err(|_| corrupt())?;
    Ok(value.encode_to_vec())
}

pub fn decode_returned_value(
    index: OplogIndex,
    result: ReturnedValue,
) -> anyhow::Result<AgentInvocationResult> {
    // The decoder text can hold a stored value, so the error names only the entry.
    let undecodable = || anyhow::anyhow!("the returned value at {index} does not decode");
    let value = golem_schema::proto::golem::schema::SchemaValue::decode(result.value.as_slice())
        .map_err(|_| undecodable())?;
    let mut unknown_binding = None;
    let value = decode_recursive_stream_value(value, |handle, _| {
        if handle as u128 >= result.stream_bindings.len() as u128 {
            unknown_binding = Some(handle);
            return Err(String::new());
        }
        Ok(SchemaValueStream::from_host_endpoint(()))
    })
    .map_err(|_| match unknown_binding {
        Some(handle) => {
            anyhow::anyhow!("unknown returned stream binding {handle} at {index}")
        }
        None => undecodable(),
    })?;
    Ok(AgentInvocationResult::AgentMethod {
        output: strip_streams(value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::Timestamp;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamBindingRecord, StreamRecordReference,
    };
    use golem_common::schema::streaming::encode_recursive_stream_value;
    use golem_common::schema::{SchemaValue, VariantValuePayload};
    use test_r::test;
    use uuid::Uuid;

    struct Reader(OplogEntry);

    #[async_trait]
    impl InvocationResultReader for Reader {
        async fn read(
            &self,
            _permit: &crate::services::oplog::ReadPermit,
            _: OplogIndex,
        ) -> anyhow::Result<OplogEntry> {
            Ok(self.0.clone())
        }

        async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
            &self,
            payload: OplogPayload<T>,
        ) -> anyhow::Result<T> {
            match payload {
                OplogPayload::Inline(value) => Ok(*value),
                _ => panic!("test uses inline payloads"),
            }
        }

        async fn download_bytes(
            &self,
            _: PayloadId,
            _: Vec<u8>,
        ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
            panic!("no test payload is external")
        }
    }

    async fn resolve(entry: OplogEntry, reference: u64) -> Result<AgentInvocationResult, String> {
        resolve_finished_result(
            &Reader(entry),
            &AgentId::from_parts(7, 1628),
            OplogIndex::from_u64(20),
            Uuid::from_u128(42).into(),
            FinishedResult::Returned(OplogIndex::from_u64(reference)),
            None,
        )
        .await
        .map_err(|error| error.to_string())
    }

    fn returned(id: u128, value: SchemaValue, bindings: usize) -> OplogEntry {
        let value = encode_recursive_stream_value(&value, |_, _| Ok(0))
            .unwrap()
            .encode_to_vec();
        OplogEntry::AgentInvocationReturned {
            timestamp: Timestamp::from(1_000),
            invocation_id: Uuid::from_u128(id).into(),
            result: OplogPayload::Inline(Box::new(ReturnedValue {
                value,
                stream_bindings: (0..bindings)
                    .map(|_| StreamBindingRecord {
                        transport_stream_id: 9,
                        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(
                            3,
                        ))),
                        role: SessionStreamRole::Output,
                    })
                    .collect(),
            })),
            method_name: Some("nested".into()),
            component_revision: ComponentRevision::INITIAL,
        }
    }

    #[test]
    async fn returned_result_projects_nested_streams_without_removing_real_units() {
        let stream = || SchemaValue::Stream(SchemaValueStream::from_host_endpoint(()));
        let unit = || SchemaValue::Tuple { elements: vec![] };
        let input = SchemaValue::Record {
            fields: vec![
                SchemaValue::U32(17),
                stream(),
                SchemaValue::List {
                    elements: vec![stream(), unit()],
                },
                SchemaValue::Variant(VariantValuePayload {
                    case: 2,
                    payload: Some(Box::new(stream())),
                }),
                unit(),
            ],
        };
        let expected = SchemaValue::Record {
            fields: vec![
                SchemaValue::U32(17),
                unit(),
                SchemaValue::List {
                    elements: vec![unit(), unit()],
                },
                SchemaValue::Variant(VariantValuePayload {
                    case: 2,
                    payload: Some(Box::new(unit())),
                }),
                unit(),
            ],
        };
        assert_eq!(
            resolve(returned(42, input, 1), 10).await.unwrap(),
            AgentInvocationResult::AgentMethod { output: expected }
        );
    }

    #[test]
    async fn returned_result_rejects_wrong_invocation_kind_position_and_binding() {
        let stream = || SchemaValue::Stream(SchemaValueStream::from_host_endpoint(()));
        assert!(
            resolve(returned(43, stream(), 1), 10)
                .await
                .unwrap_err()
                .contains("another invocation")
        );
        assert!(
            resolve(
                OplogEntry::Suspend {
                    timestamp: Timestamp::from(1_000)
                },
                10
            )
            .await
            .unwrap_err()
            .contains("not AgentInvocationReturned")
        );
        for reference in [20, 21] {
            assert!(
                resolve(returned(42, stream(), 1), reference)
                    .await
                    .unwrap_err()
                    .contains("non-earlier")
            );
        }
        assert!(
            resolve(returned(42, stream(), 0), 10)
                .await
                .unwrap_err()
                .contains("unknown returned stream binding")
        );
    }

    enum Failure {
        Read(OplogReadError),
        Download(fn() -> OplogPayloadDownloadError),
    }

    struct FailingReader(OplogEntry, Failure);

    #[async_trait]
    impl InvocationResultReader for FailingReader {
        async fn read(
            &self,
            _permit: &crate::services::oplog::ReadPermit,
            _: OplogIndex,
        ) -> anyhow::Result<OplogEntry> {
            match &self.1 {
                Failure::Read(error) => Err(anyhow::Error::new(UnreadableOplog::new(
                    &AgentId::from_parts(5, 1628),
                    error.clone(),
                ))),
                Failure::Download(_) => Ok(self.0.clone()),
            }
        }

        async fn download<T: BinaryCodec + Debug + Clone + PartialEq + Send + Sync + 'static>(
            &self,
            _: OplogPayload<T>,
        ) -> anyhow::Result<T> {
            match &self.1 {
                Failure::Download(error) => Err(anyhow::Error::new(error())),
                Failure::Read(_) => panic!("the read fails first"),
            }
        }

        async fn download_bytes(
            &self,
            _: PayloadId,
            _: Vec<u8>,
        ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
            panic!("no test payload is external")
        }
    }

    async fn classify(
        entry: OplogEntry,
        failure: Failure,
        result: FinishedResult,
    ) -> UnreadableOplog {
        let payload = match &result {
            FinishedResult::Returned(index) => *index,
            FinishedResult::Payload(_) => OplogIndex::from_u64(20),
        };
        let error = resolve_finished_result(
            &FailingReader(entry, failure),
            &AgentId::from_parts(7, 1628),
            OplogIndex::from_u64(20),
            Uuid::from_u128(42).into(),
            result,
            None,
        )
        .await
        .unwrap_err();
        unreadable_invocation_result(
            &AgentId::from_parts(7, 1628),
            OplogIndex::from_u64(20),
            payload,
            error,
        )
    }

    #[test]
    async fn a_failed_result_resolution_keeps_its_read_class_and_entry() {
        let agent = AgentId::from_parts(7, 1628);
        let reference = || FinishedResult::Returned(OplogIndex::from_u64(10));
        let inline = || {
            FinishedResult::Payload(OplogPayload::SerializedInline {
                bytes: vec![255],
                cached: None,
            })
        };
        let backend = || OplogPayloadDownloadError::Backend(anyhow::anyhow!("no answer"));
        let corrupt = || OplogPayloadDownloadError::Corrupt(anyhow::anyhow!("bad version"));
        let unit = || SchemaValue::Tuple { elements: vec![] };

        // A read of the referenced entry keeps its own error and agent.
        let read = classify(
            returned(42, unit(), 0),
            Failure::Read(OplogReadError::source_unavailable(
                OplogReadSource::Other("primary"),
                "no answer",
            )),
            reference(),
        )
        .await;
        assert!(read.is_transient(), "{read:?}");
        assert_eq!(read.agent_id, AgentId::from_parts(5, 1628));

        // A payload of either result form names the entry that holds it.
        for (result, index) in [(reference(), 10), (inline(), 20)] {
            let transient = classify(
                returned(42, unit(), 0),
                Failure::Download(backend),
                result.clone(),
            )
            .await;
            assert!(transient.is_transient(), "{transient:?}");
            assert_eq!(transient.agent_id, agent);
            assert!(
                transient
                    .to_string()
                    .contains(&format!("oplog index {index}")),
                "{transient}"
            );
            let malformed =
                classify(returned(42, unit(), 0), Failure::Download(corrupt), result).await;
            assert!(
                matches!(malformed.error, OplogReadError::Corruption { .. }),
                "{malformed:?}"
            );
            assert!(
                malformed
                    .to_string()
                    .contains(&format!("oplog index {index}")),
                "{malformed}"
            );
        }

        // An invalid reference is corrupt history at the terminal and shows no stored value.
        let invalid = classify(
            returned(43, SchemaValue::U32(987_654_321), 0),
            Failure::Download(backend),
            reference(),
        )
        .await;
        assert!(!invalid.is_transient());
        let OplogReadError::Corruption { detail, .. } = &invalid.error else {
            panic!("an invalid reference is corrupt history, got {invalid:?}");
        };
        assert!(
            detail.starts_with("invalid invocation result at oplog index 20: "),
            "{detail}"
        );
        assert!(detail.contains("another invocation"), "{detail}");
        assert!(!detail.contains("987654321"), "{detail}");
    }

    #[test]
    async fn a_malformed_returned_scalar_is_corrupt_without_its_value() {
        use golem_schema::proto::golem::schema::{SchemaValue as ProtoSchemaValue, schema_value};

        let mut entry = returned(42, SchemaValue::Tuple { elements: vec![] }, 0);
        let OplogEntry::AgentInvocationReturned { result, .. } = &mut entry else {
            unreachable!()
        };
        // 55296 is a surrogate, not a char; the decoder names it in its error text.
        *result = OplogPayload::Inline(Box::new(ReturnedValue {
            value: ProtoSchemaValue {
                value: Some(schema_value::Value::CharValue(55_296)),
            }
            .encode_to_vec(),
            stream_bindings: vec![],
        }));
        let error = resolve_finished_result(
            &Reader(entry),
            &AgentId::from_parts(7, 1628),
            OplogIndex::from_u64(20),
            Uuid::from_u128(42).into(),
            FinishedResult::Returned(OplogIndex::from_u64(10)),
            None,
        )
        .await
        .unwrap_err();
        let unreadable = unreadable_invocation_result(
            &AgentId::from_parts(7, 1628),
            OplogIndex::from_u64(20),
            OplogIndex::from_u64(10),
            error,
        );
        let OplogReadError::Corruption { detail, .. } = &unreadable.error else {
            panic!("a malformed value is corrupt history, got {unreadable:?}");
        };
        assert_eq!(unreadable.agent_id, AgentId::from_parts(7, 1628));
        assert_eq!(
            detail,
            "invalid invocation result at oplog index 20: the returned value at 10 does not decode"
        );
        assert!(!unreadable.to_string().contains("55296"), "{unreadable}");
    }
}

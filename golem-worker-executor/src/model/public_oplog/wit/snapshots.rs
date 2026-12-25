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

use super::*;

impl From<PublicUpdateDescription> for oplog::UpdateDescription {
    fn from(value: PublicUpdateDescription) -> Self {
        match value {
            PublicUpdateDescription::Automatic(_) => Self::AutoUpdate,
            PublicUpdateDescription::SnapshotAssistedAutomatic(_) => {
                Self::SnapshotAssistedAutomatic
            }
            PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
                payload,
                mime_type,
                filesystem_snapshot,
            }) => Self::SnapshotBased(oplog::SnapshotBasedUpdateParameters {
                payload,
                mime_type,
                filesystem_snapshot,
            }),
        }
    }
}

impl TryFrom<oplog::RawUpdateDescription> for golem_common::model::oplog::UpdateDescription {
    type Error = String;

    fn try_from(desc: oplog::RawUpdateDescription) -> Result<Self, String> {
        match desc {
            oplog::RawUpdateDescription::Automatic(target_revision) => Ok(Self::Automatic {
                target_revision: golem_common::model::component::ComponentRevision::try_from(
                    target_revision,
                )
                .map_err(|e| e.to_string())?,
            }),
            oplog::RawUpdateDescription::SnapshotAssistedAutomatic(update) => {
                Ok(Self::SnapshotAssistedAutomatic {
                    target_revision: golem_common::model::component::ComponentRevision::try_from(
                        update.target_revision,
                    )
                    .map_err(|e| e.to_string())?,
                    source_component_revision:
                        golem_common::model::component::ComponentRevision::try_from(
                            update.source_component_revision,
                        )
                        .map_err(|e| e.to_string())?,
                    source_revision_start_index: golem_common::model::oplog::OplogIndex::from_u64(
                        update.source_revision_start_index,
                    ),
                    snapshot_index: golem_common::model::oplog::OplogIndex::from_u64(
                        update.snapshot_index,
                    ),
                    snapshot_revision: golem_common::model::component::ComponentRevision::try_from(
                        update.snapshot_revision,
                    )
                    .map_err(|e| e.to_string())?,
                    filesystem_snapshot: update
                        .filesystem_snapshot
                        .map(|name| name.parse())
                        .transpose()?,
                    snapshot_bootstrap: update.snapshot_bootstrap.map(oplog_region_from_wit),
                })
            }
            oplog::RawUpdateDescription::SnapshotBased(sbu) => Ok(Self::SnapshotBased {
                target_revision: golem_common::model::component::ComponentRevision::try_from(
                    sbu.target_revision,
                )
                .map_err(|e| e.to_string())?,
                payload: oplog_payload_from_wit(sbu.payload),
                mime_type: sbu.mime_type,
                filesystem_snapshot: sbu
                    .filesystem_snapshot
                    .map(|name| name.parse())
                    .transpose()?,
            }),
        }
    }
}

pub(super) fn multipart_to_raw(multipart: MultipartSnapshotData) -> (Vec<u8>, String) {
    use golem_common::base_model::oplog::multipart::extract_boundary;

    let boundary = extract_boundary(&multipart.mime_type)
        .unwrap_or("boundary")
        .to_string();

    let mut output = Vec::new();
    for part in &multipart.parts {
        output.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        output.extend_from_slice(format!("Content-Type: {}\r\n", part.content_type).as_bytes());
        output.extend_from_slice(
            format!(
                "Content-Disposition: attachment; name=\"{}\"\r\n",
                part.name
            )
            .as_bytes(),
        );
        output.extend_from_slice(b"\r\n");
        match &part.data {
            MultipartPartData::Json(json) => {
                output.extend_from_slice(
                    serde_json::to_vec(&json.data)
                        .unwrap_or_default()
                        .as_slice(),
                );
            }
            MultipartPartData::Raw(raw) => {
                output.extend_from_slice(&raw.data);
            }
        }
        output.extend_from_slice(b"\r\n");
    }
    output.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (output, multipart.mime_type)
}

impl TryFrom<golem_common::model::oplog::UpdateDescription> for oplog::RawUpdateDescription {
    type Error = String;

    fn try_from(desc: golem_common::model::oplog::UpdateDescription) -> Result<Self, String> {
        use golem_common::model::oplog::UpdateDescription;
        match desc {
            UpdateDescription::Automatic { target_revision } => {
                Ok(Self::Automatic(target_revision.into()))
            }
            UpdateDescription::SnapshotAssistedAutomatic {
                target_revision,
                source_component_revision,
                source_revision_start_index,
                snapshot_index,
                snapshot_revision,
                filesystem_snapshot,
                snapshot_bootstrap,
            } => Ok(Self::SnapshotAssistedAutomatic(
                oplog::RawSnapshotAssistedAutomaticUpdate {
                    target_revision: target_revision.into(),
                    source_component_revision: source_component_revision.into(),
                    source_revision_start_index: source_revision_start_index.into(),
                    snapshot_index: snapshot_index.into(),
                    snapshot_revision: snapshot_revision.into(),
                    filesystem_snapshot: filesystem_snapshot.map(String::from),
                    snapshot_bootstrap: snapshot_bootstrap.map(oplog_region_to_wit),
                },
            )),
            UpdateDescription::SnapshotBased {
                target_revision,
                payload,
                mime_type,
                filesystem_snapshot,
            } => Ok(Self::SnapshotBased(oplog::RawSnapshotBasedUpdate {
                target_revision: target_revision.into(),
                payload: oplog_payload_to_wit(payload)?,
                mime_type,
                filesystem_snapshot: filesystem_snapshot.map(String::from),
            })),
        }
    }
}

impl From<RawSnapshotData> for crate::preview2::golem_api_1_x::host::Snapshot {
    fn from(value: RawSnapshotData) -> Self {
        Self {
            payload: value.data,
            mime_type: value.mime_type,
        }
    }
}

impl From<crate::preview2::golem_api_1_x::host::Snapshot> for RawSnapshotData {
    fn from(value: crate::preview2::golem_api_1_x::host::Snapshot) -> Self {
        Self {
            data: value.payload,
            mime_type: value.mime_type,
        }
    }
}

pub(super) fn hash_to_wit(hash: golem_common::base_model::diff::Hash) -> Vec<u8> {
    hash.into_blake3().as_bytes().to_vec()
}

fn hash_from_wit(bytes: &[u8], what: &str) -> Result<golem_common::base_model::diff::Hash, String> {
    Ok(golem_common::base_model::diff::Hash::new(
        blake3::Hash::from_slice(bytes).map_err(|err| format!("Invalid {what}: {err}"))?,
    ))
}

pub(super) fn runtime_image_binding_to_wit(
    binding: RuntimeImageBinding,
) -> oplog::RuntimeImageBinding {
    oplog::RuntimeImageBinding {
        component_revision: binding.component_revision.into(),
        wasm_hash: hash_to_wit(binding.wasm_hash),
        format_version: binding.format_version,
    }
}

fn runtime_image_binding_from_wit(
    binding: oplog::RuntimeImageBinding,
) -> Result<RuntimeImageBinding, String> {
    Ok(RuntimeImageBinding {
        component_revision: binding.component_revision.try_into()?,
        wasm_hash: hash_from_wit(&binding.wasm_hash, "runtime image Wasm hash")?,
        format_version: binding.format_version,
    })
}

pub(super) fn runtime_image_base_to_wit(base: RuntimeImageBase) -> oplog::RuntimeImageBase {
    match base {
        RuntimeImageBase::Full(_) => oplog::RuntimeImageBase::Full,
        RuntimeImageBase::Link(link) => oplog::RuntimeImageBase::Link(link.base.into()),
    }
}

fn runtime_image_base_from_wit(base: oplog::RuntimeImageBase) -> RuntimeImageBase {
    match base {
        oplog::RuntimeImageBase::Full => RuntimeImageBase::Full(Empty {}),
        oplog::RuntimeImageBase::Link(base) => RuntimeImageBase::Link(RuntimeImageLink {
            base: golem_common::model::OplogIndex::from_u64(base),
        }),
    }
}

pub(super) fn runtime_image_open_entries_to_wit(
    open_entries: RuntimeImageOpenEntries,
) -> oplog::RuntimeImageOpenEntries {
    oplog::RuntimeImageOpenEntries {
        invocations: open_entries
            .invocations
            .into_iter()
            .map(u64::from)
            .collect(),
        calls: open_entries.calls.into_iter().map(u64::from).collect(),
    }
}

fn runtime_image_open_entries_from_wit(
    open_entries: oplog::RuntimeImageOpenEntries,
) -> RuntimeImageOpenEntries {
    let indexes = |indexes: Vec<u64>| {
        indexes
            .into_iter()
            .map(golem_common::model::OplogIndex::from_u64)
            .collect()
    };
    RuntimeImageOpenEntries {
        invocations: indexes(open_entries.invocations),
        calls: indexes(open_entries.calls),
    }
}

pub(super) fn raw_snapshot_state_to_wit(
    state: SnapshotState,
) -> Result<oplog::RawSnapshotState, String> {
    Ok(match state {
        SnapshotState::Application { data, mime_type } => {
            oplog::RawSnapshotState::Application(oplog::RawApplicationSnapshot {
                data: oplog_payload_to_wit(data)?,
                mime_type,
            })
        }
        SnapshotState::RuntimeImage {
            payload,
            size,
            base,
            binding,
            digest,
            open_entries,
        } => oplog::RawSnapshotState::RuntimeImage(oplog::RawRuntimeImage {
            payload: oplog_payload_to_wit(payload)?,
            size,
            base: runtime_image_base_to_wit(base),
            binding: runtime_image_binding_to_wit(*binding),
            digest: hash_to_wit(*digest),
            open_entries: runtime_image_open_entries_to_wit(*open_entries),
        }),
    })
}

pub(super) fn raw_snapshot_state_from_wit(
    state: oplog::RawSnapshotState,
) -> Result<SnapshotState, String> {
    Ok(match state {
        oplog::RawSnapshotState::Application(application) => SnapshotState::Application {
            data: oplog_payload_from_wit(application.data),
            mime_type: application.mime_type,
        },
        oplog::RawSnapshotState::RuntimeImage(image) => SnapshotState::RuntimeImage {
            payload: oplog_payload_from_wit(image.payload),
            size: image.size,
            base: runtime_image_base_from_wit(image.base),
            binding: Box::new(runtime_image_binding_from_wit(image.binding)?),
            digest: Box::new(hash_from_wit(&image.digest, "runtime image digest")?),
            open_entries: Box::new(runtime_image_open_entries_from_wit(image.open_entries)),
        },
    })
}

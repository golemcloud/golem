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

use crate::base_model::environment::EnvironmentId;
use crate::{declare_revision, declare_structs, newtype_uuid};

newtype_uuid!(VolumeId);
declare_revision!(VolumeRevision);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub enum VolumeKind {
    S3,
}

declare_structs! {
    /// The storage target and credential reference for one volume revision.
    pub struct VolumeConfig {
        pub kind: VolumeKind,
        pub endpoint: Option<String>,
        pub bucket: String,
        pub prefix: String,
        pub region: String,
        /// The path of the secret that holds the static AWS keys.
        pub auth: String,
    }

    pub struct Volume {
        pub id: VolumeId,
        pub environment_id: EnvironmentId,
        pub name: String,
        pub revision: VolumeRevision,
        pub config: VolumeConfig,
    }

    pub struct VolumeCreation {
        pub name: String,
        pub config: VolumeConfig,
    }

    pub struct VolumeUpdate {
        pub current_revision: VolumeRevision,
        pub config: VolumeConfig,
    }
}

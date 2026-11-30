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

/// The storage target and credential reference for one volume revision.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase", example))]
#[serde(rename_all = "camelCase")]
pub struct VolumeConfig {
    pub kind: VolumeKind,
    #[cfg_attr(feature = "full", oai(nullable))]
    pub endpoint: Option<String>,
    pub bucket: String,
    /// An empty root prefix or a relative directory path ending in '/', at most 1024 bytes.
    pub prefix: String,
    pub region: String,
    /// The path of the secret that holds the static AWS keys.
    pub auth: String,
}

#[cfg(feature = "full")]
impl poem_openapi::types::Example for VolumeConfig {
    fn example() -> Self {
        Self {
            kind: VolumeKind::S3,
            endpoint: None,
            bucket: "example-bucket".into(),
            prefix: "corpus/".into(),
            region: "us-east-1".into(),
            auth: "corpus-reader".into(),
        }
    }
}

impl std::fmt::Debug for VolumeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolumeConfig")
            .field("kind", &self.kind)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

declare_structs! {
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
        /// The current revision, in the inclusive range 0..=9223372036854775807.
        pub current_revision: VolumeRevision,
        pub config: VolumeConfig,
    }
}

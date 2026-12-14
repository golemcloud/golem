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

use crate::base_model::agent_secret::AgentSecretPath;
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

pub const INVALID_VOLUME_AUTH: &str = "Supply an auth secret reference, not AWS credentials";

crate::declare_transparent_newtypes! {
    /// Exact environment secret path.
    #[cfg_attr(feature = "full", oai(to_header = false))]
    pub struct VolumeAuthPath(pub AgentSecretPath);
}

impl VolumeAuthPath {
    pub fn segments(&self) -> &[String] {
        let Self(AgentSecretPath(segments)) = self;
        segments
    }
}

macro_rules! volume_config {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
        #[cfg_attr(feature = "full", derive(poem_openapi::Object))]
        #[cfg_attr(feature = "full", oai(rename_all = "camelCase", example))]
        #[serde(rename_all = "camelCase")]
        pub struct $name {
            pub kind: VolumeKind,
            #[cfg_attr(feature = "full", oai(nullable))]
            pub endpoint: Option<String>,
            pub bucket: String,
            /// An empty root prefix or a relative directory path ending in '/', at most 1024 bytes.
            pub prefix: String,
            pub region: String,
            /// The exact path of the environment secret, as an array of segments. This is not the secret value.
            pub auth: VolumeAuthPath,
        }

        #[cfg(feature = "full")]
        impl poem_openapi::types::Example for $name {
            fn example() -> Self {
                Self {
                    kind: VolumeKind::S3,
                    endpoint: None,
                    bucket: "example-bucket".into(),
                    prefix: "corpus/".into(),
                    region: "us-east-1".into(),
                    auth: VolumeAuthPath(AgentSecretPath(vec!["aws".into(), "corpus-reader".into()])),
                }
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("kind", &self.kind)
                    .field("bucket", &self.bucket)
                    .field("prefix", &self.prefix)
                    .field("region", &self.region)
                    .finish_non_exhaustive()
            }
        }
    };
}

volume_config!(
    /// The storage target and exact credential reference for one volume revision.
    VolumeConfig
);

volume_config!(
    /// A storage target and credential reference to save. The path needs at least one segment.
    /// Each segment starts with an ASCII letter and contains only ASCII letters, digits, hyphens, and underscores.
    /// The catalog stores and returns the submitted segments without normalization.
    VolumeConfigInput
);

declare_structs! {
    #[cfg_attr(feature = "full", oai(example))]
    pub struct Volume {
        pub id: VolumeId,
        pub environment_id: EnvironmentId,
        pub name: String,
        pub revision: VolumeRevision,
        pub config: VolumeConfig,
    }

    #[cfg_attr(feature = "full", oai(example))]
    pub struct VolumeCreation {
        pub name: String,
        pub config: VolumeConfigInput,
    }

    #[cfg_attr(feature = "full", oai(example))]
    pub struct VolumeUpdate {
        /// The current revision, in the inclusive range 0..=9223372036854775807.
        pub current_revision: VolumeRevision,
        pub config: VolumeConfigInput,
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::Example for Volume {
    fn example() -> Self {
        Self {
            id: VolumeId(uuid::Uuid::from_u128(1)),
            environment_id: EnvironmentId(uuid::Uuid::from_u128(2)),
            name: VolumeCreation::example().name,
            revision: VolumeRevision::INITIAL,
            config: VolumeConfig::example(),
        }
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::Example for VolumeCreation {
    fn example() -> Self {
        Self {
            name: "corpus".into(),
            config: VolumeConfigInput::example(),
        }
    }
}

#[cfg(feature = "full")]
impl poem_openapi::types::Example for VolumeUpdate {
    fn example() -> Self {
        Self {
            current_revision: VolumeRevision::INITIAL,
            config: VolumeConfigInput {
                bucket: "archive-bucket".into(),
                ..VolumeConfigInput::example()
            },
        }
    }
}

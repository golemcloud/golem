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

use crate::base_model::agent_config::{SharedConfigId, SharedConfigRevision};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::render_config_path;
use crate::schema::{ExternalSchemaValue, SchemaGraph, SchemaType};
use crate::{declare_structs, declare_transparent_newtypes};
use std::fmt::Display;

declare_transparent_newtypes! {
    /// Shared config path with exact, case-sensitive segments. An environment's secrets use the
    /// same paths, so a secret and a shared config value cannot have the same one.
    #[derive(Eq, Hash, PartialOrd, Ord)]
    #[cfg_attr(feature = "full", oai(to_header = false))]
    pub struct SharedConfigPath(pub Vec<String>);
}

impl Display for SharedConfigPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", render_config_path(&self.0))
    }
}

declare_structs! {
    /// A public config value that the environment's agents and tools share.
    pub struct SharedConfig {
        pub id: SharedConfigId,
        pub environment_id: EnvironmentId,
        pub path: SharedConfigPath,
        pub revision: SharedConfigRevision,
        /// The type of the value. It never changes for this ID.
        pub schema: SchemaGraph,
        /// The value, or null when it is not initialized. A configured absence is an `option`
        /// value without an inner value, not null. A secret in the value is the UUID of the secret.
        pub value: Option<ExternalSchemaValue>,
    }

    pub struct SharedConfigCreation {
        pub path: SharedConfigPath,
        /// The type of the value. It cannot be changed later.
        pub schema: SchemaGraph,
        /// The initial value. Without it the shared config is created uninitialized. A configured
        /// absence is an `option` value without an inner value. A secret in the value is the UUID
        /// of the secret.
        pub value: Option<ExternalSchemaValue>,
    }
}

/// The schema that a stored value of `schema` has: a secret is stored as the UUID of the secret.
pub fn stored_value_schema(schema: &SchemaGraph) -> SchemaGraph {
    let mut stored = schema.clone();
    replace_secrets_with_ids(&mut stored.root);
    for def in &mut stored.defs {
        replace_secrets_with_ids(&mut def.body);
    }
    stored
}

fn replace_secrets_with_ids(ty: &mut SchemaType) {
    match ty {
        SchemaType::Secret { .. } => *ty = SchemaType::uuid(),
        SchemaType::Record { fields, .. } => fields
            .iter_mut()
            .for_each(|field| replace_secrets_with_ids(&mut field.body)),
        SchemaType::Tuple { elements, .. } => {
            elements.iter_mut().for_each(replace_secrets_with_ids)
        }
        SchemaType::Option { inner, .. } => replace_secrets_with_ids(inner),
        SchemaType::List { element, .. } | SchemaType::FixedList { element, .. } => {
            replace_secrets_with_ids(element)
        }
        SchemaType::Map { key, value, .. } => {
            replace_secrets_with_ids(key);
            replace_secrets_with_ids(value);
        }
        SchemaType::Variant { cases, .. } => cases
            .iter_mut()
            .filter_map(|case| case.payload.as_mut())
            .for_each(replace_secrets_with_ids),
        SchemaType::Result { spec, .. } => spec
            .ok
            .iter_mut()
            .chain(&mut spec.err)
            .for_each(|ty| replace_secrets_with_ids(ty)),
        SchemaType::Union { spec, .. } => spec
            .branches
            .iter_mut()
            .for_each(|branch| replace_secrets_with_ids(&mut branch.body)),
        _ => {}
    }
}

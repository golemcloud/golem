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

//! The card model used by 2.0. This module does not select the live authorization model.

macro_rules! text_codec {
    ($ty:ty) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <String as serde::Deserialize>::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }

        #[cfg(feature = "full")]
        impl desert_rust::BinarySerializer for $ty {
            fn serialize<O: desert_rust::BinaryOutput>(
                &self,
                context: &mut desert_rust::SerializationContext<O>,
            ) -> desert_rust::Result<()> {
                desert_rust::BinarySerializer::serialize(&self.to_string(), context)
            }
        }

        #[cfg(feature = "full")]
        impl desert_rust::BinaryDeserializer for $ty {
            fn deserialize(
                context: &mut desert_rust::DeserializationContext<'_>,
            ) -> desert_rust::Result<Self> {
                let text: String = desert_rust::BinaryDeserializer::deserialize(context)?;
                text.parse()
                    .map_err(|error: <$ty as std::str::FromStr>::Err| {
                        desert_rust::Error::DeserializationFailure(error.to_string())
                    })
            }
        }
    };
}

mod card_id;
mod containment;
mod creation;
mod defaults;
mod delivery;
mod evaluation;
mod grant;
mod invocation_wallet;
mod owner;
mod parsing;
mod pattern;
mod types;

pub use card_id::*;
pub use containment::*;
pub use creation::*;
pub use defaults::*;
pub use delivery::*;
pub use evaluation::*;
pub use grant::*;
pub use invocation_wallet::*;
pub use owner::*;
pub use parsing::ParseError;
pub use pattern::*;
pub use types::*;

#[cfg(test)]
mod containment_tests;
#[cfg(test)]
mod creation_tests;
#[cfg(test)]
mod defaults_tests;
#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod evaluation_tests;
#[cfg(test)]
mod tests;

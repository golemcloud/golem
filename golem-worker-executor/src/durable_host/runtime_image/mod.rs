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

//! Runtime images: an agent's component instance captured as its Wasm state, and restored
//! into a fresh instance in place of the guest's `load-snapshot`.

pub mod agent;
pub mod codec;
pub mod memory;
pub(crate) mod open_entries;
pub mod pagemap;
pub mod recipes;
pub(crate) mod recovery;
pub mod resources;
pub mod state;
pub(crate) mod suspended;

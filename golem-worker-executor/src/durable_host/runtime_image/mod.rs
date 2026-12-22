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

//! Runtime images: an idle agent's component instance captured as its Wasm state, and restored
//! into a fresh instance in place of the guest's `load-snapshot`.

pub mod agent;
pub mod codec;
pub mod memory;
pub mod pagemap;
pub mod recipes;
pub(crate) mod recovery;
pub mod resources;
pub mod state;

use crate::services::oplog::{Oplog, UnreadableOplog};
use golem_common::model::oplog::{OplogEntry, OplogIndex};

/// The authority of a restore to read history: the entries of an image chain, and the entries
/// that a host resource record names by index.
pub struct ImageRead(());

/// Reads the entry at `index` for a restore.
pub(crate) async fn read_recorded_entry(
    oplog: &dyn Oplog,
    index: OplogIndex,
) -> Result<OplogEntry, UnreadableOplog> {
    oplog.read(&ImageRead(()).into(), index).await
}

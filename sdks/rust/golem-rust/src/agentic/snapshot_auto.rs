// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

/// Wrapper for save dispatch using the autoref specialization trick.
///
/// When `T: Serialize`, `SaveHelper<T>` has an inherent `snapshot_save` method (preferred
/// by method resolution). For all `T`, the `SnapshotSaveFallback` trait provides a fallback
/// `snapshot_save` that is only used when the inherent method doesn't exist.
pub struct SaveHelper<'a, T>(pub &'a T);

// -- Save --

pub trait SnapshotSaveFallback {
    fn snapshot_save(&self) -> Result<super::SnapshotData, String>;
}

// Fallback: trait impl on SaveHelper<T> — lower priority than inherent methods
impl<T> SnapshotSaveFallback for SaveHelper<'_, T> {
    fn snapshot_save(&self) -> Result<super::SnapshotData, String> {
        Err("snapshot not implemented: agent type does not implement serde::Serialize + serde::de::DeserializeOwned".to_string())
    }
}

// Serde path: inherent method on SaveHelper<T> when T: Serialize — higher priority
impl<T: serde::Serialize> SaveHelper<'_, T> {
    pub fn snapshot_save(&self) -> Result<super::SnapshotData, String> {
        let data = serde_json::to_vec(self.0)
            .map_err(|e| format!("Failed to serialize agent snapshot: {}", e))?;
        Ok(super::SnapshotData::Json(data))
    }
}

/// Save and load dispatch for an agent whose periodic snapshots are runtime images. Its manual
/// snapshot-based updates still use the JSON codec when `T` implements `Serialize` and
/// `DeserializeOwned`. For any other `T`, the fallback traits give `None`: the agent has no
/// snapshot code, and its save and load decline.
pub struct ImageAgentCodec<'a, T>(pub &'a T);

/// Load dispatch for [`ImageAgentCodec`], without an agent value.
pub struct ImageAgentLoader<T>(pub std::marker::PhantomData<T>);

pub trait ImageAgentSaveFallback {
    fn json_snapshot_save(&self) -> Option<Result<super::SnapshotData, String>>;
}

impl<T> ImageAgentSaveFallback for ImageAgentCodec<'_, T> {
    fn json_snapshot_save(&self) -> Option<Result<super::SnapshotData, String>> {
        None
    }
}

impl<T: serde::Serialize + serde::de::DeserializeOwned> ImageAgentCodec<'_, T> {
    pub fn json_snapshot_save(&self) -> Option<Result<super::SnapshotData, String>> {
        Some(SaveHelper(self.0).snapshot_save())
    }
}

pub trait ImageAgentLoadFallback<T> {
    fn json_snapshot_load(&self, bytes: &[u8]) -> Option<Result<T, String>>;
}

impl<T> ImageAgentLoadFallback<T> for ImageAgentLoader<T> {
    fn json_snapshot_load(&self, _bytes: &[u8]) -> Option<Result<T, String>> {
        None
    }
}

impl<T: serde::Serialize + serde::de::DeserializeOwned> ImageAgentLoader<T> {
    pub fn json_snapshot_load(&self, bytes: &[u8]) -> Option<Result<T, String>> {
        Some(
            serde_json::from_slice::<T>(bytes)
                .map_err(|e| format!("Failed to deserialize agent snapshot: {}", e)),
        )
    }
}

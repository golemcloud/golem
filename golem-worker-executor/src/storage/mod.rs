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

pub mod indexed;
pub mod keyvalue;
pub mod scheduler;

use std::time::Duration;

/// The capacity of the database cache of one multi-SQLite storage. Each SQLite connection runs on
/// its own OS thread, so this capacity, and not the number of agents that were touched, limits
/// the threads that cached databases keep. It is not a hard limit on open pools: a pool opens
/// before the cache applies its capacity, and an evicted pool closes only after the operations
/// that use it complete.
pub(crate) const MULTI_SQLITE_CACHED_DATABASES: usize = 64;

/// A cached database becomes eligible for eviction after this duration without access. The cache
/// sweeps once a minute, so the next sweep evicts the database, up to two minutes after its last
/// access.
const MULTI_SQLITE_IDLE_DATABASE_TTL: Duration = Duration::from_secs(60);

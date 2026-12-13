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

/// The number of databases that one multi-SQLite storage keeps open. Each SQLite connection runs
/// on its own OS thread, so this bound, and not the number of agents, limits the threads of the
/// storage.
const MULTI_SQLITE_MAX_OPEN_DATABASES: usize = 64;

/// A multi-SQLite storage closes a database that had no access for this duration.
const MULTI_SQLITE_IDLE_DATABASE_TTL: Duration = Duration::from_secs(60);

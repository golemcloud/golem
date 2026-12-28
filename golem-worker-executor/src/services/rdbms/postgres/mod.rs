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

mod sqlx_rdbms;
pub mod types;

use crate::services::golem_config::RdbmsConfig;
use crate::services::rdbms::{Rdbms, RdbmsType};
use desert_rust::BinaryCodec;
use std::fmt::Display;
use std::sync::Arc;

pub(crate) const POSTGRES: &str = "postgres";

#[derive(Debug, Clone, Default, PartialEq, BinaryCodec)]
pub struct PostgresType;

impl PostgresType {
    pub fn new_rdbms(config: RdbmsConfig) -> Arc<dyn Rdbms<PostgresType> + Send + Sync> {
        sqlx_rdbms::new(config)
    }
}

impl RdbmsType for PostgresType {
    type DbColumn = types::DbColumn;
    type DbValue = types::DbValue;

    fn is_builtin_text_parameter(value: &Self::DbValue) -> bool {
        matches!(value, types::DbValue::Text(_))
    }

    fn record_keeps(value: &Self::DbValue) -> bool {
        value.is_kept_by_record()
    }

    fn durability_connection_interface() -> &'static str {
        "rdbms::postgres::db-connection"
    }

    fn durability_transaction_interface() -> &'static str {
        "rdbms::postgres::db-transaction"
    }

    fn durability_result_stream_interface() -> &'static str {
        "rdbms::postgres::db-result-stream"
    }
}

impl Display for PostgresType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{POSTGRES}")
    }
}

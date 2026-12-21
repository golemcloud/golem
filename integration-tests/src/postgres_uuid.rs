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

use anyhow::ensure;
use bytes::Bytes;
use golem_common::base_model::type_id::TypeId;
use golem_common::model::agent::{AgentMode, OwnedAgentId};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, ShardEpoch};
use golem_service_support::config::DbConfig;
use golem_test_framework::components::rdb::{Rdb, docker_postgres::DockerPostgresRdb};
use golem_worker_executor::services::golem_config::IndexedStoragePostgresConfig;
use golem_worker_executor::storage::indexed::{
    IndexedStorage, IndexedStorageMetaNamespace, IndexedStorageNamespace,
    postgres::PostgresIndexedStorage,
};
use test_r::test;
use uuid::Uuid;

#[test]
async fn postgres_uuidv8_adapter_contract() -> anyhow::Result<()> {
    const SERVICE: &str = "postgres-uuidv8-test";
    const ENTITY: &str = "oplog";
    const ENTRIES: u64 = 10;

    let db = DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await;
    let DbConfig::Postgres(config) = db.info().config("postgres_uuidv8_test", false) else {
        unreachable!()
    };
    let outcome = async {
        let store = PostgresIndexedStorage::configured(&IndexedStoragePostgresConfig::new(config))
            .await
            .map_err(anyhow::Error::msg)?;
        let env = EnvironmentId(Uuid::from_u128(2));
        let other_env = EnvironmentId(Uuid::from_u128(1));
        let owner = |env, tag, id| OwnedAgentId::new(env, &AgentId::from_parts(tag, id));
        let namespace = |owned_agent_id| IndexedStorageNamespace::OpLog {
            owned_agent_id,
            agent_mode: AgentMode::Durable,
        };
        let target = owner(env, 3, 2);
        let first = owner(env, 3, 1);
        let third = owner(env, 3, 3);
        let read_target = owner(other_env, 3, 1);
        let entries = (1..=ENTRIES)
            .map(|idx| (idx, Bytes::from(vec![idx as u8; 256])))
            .collect::<Vec<_>>();
        for id in [
            third,
            read_target.clone(),
            owner(env, 2, 1),
            target.clone(),
            owner(env, 4, 1),
            first.clone(),
        ] {
            let key = id.storage_key();
            store
                .append_many(
                    SERVICE,
                    "seed",
                    ENTITY,
                    &namespace(id),
                    &key,
                    entries.clone().into(),
                    None,
                )
                .await?;
        }

        let key = target.storage_key();
        let append_ns = namespace(target);
        let epoch = ShardEpoch(1);
        store
            .set_key_epoch(SERVICE, "append", append_ns.clone(), &key, epoch)
            .await?;
        let value = vec![0xa5; 256];
        store
            .append(
                SERVICE,
                "append",
                ENTITY,
                append_ns.clone(),
                &key,
                ENTRIES + 1,
                value.clone(),
                Some(epoch),
            )
            .await?;

        let appended = store
            .read(
                SERVICE,
                "verify",
                ENTITY,
                append_ns,
                &key,
                ENTRIES + 1,
                ENTRIES + 1,
            )
            .await?;
        ensure!(
            appended == vec![(ENTRIES + 1, value)],
            "wrong fenced append result"
        );

        let read_key = read_target.storage_key();
        let read = store
            .read(
                SERVICE,
                "read",
                ENTITY,
                namespace(read_target),
                &read_key,
                1,
                ENTRIES,
            )
            .await?;
        ensure!(
            read.iter()
                .map(|(idx, bytes)| (*idx, bytes.as_slice()))
                .eq(entries.iter().map(|(idx, bytes)| (*idx, bytes.as_ref()))),
            "wrong point read result"
        );

        let prefix = OwnedAgentId::type_storage_key_prefix(env, TypeId::try_from(3u32).unwrap());
        let (resume, page) = store
            .scan_stable(
                SERVICE,
                "prefix",
                IndexedStorageMetaNamespace::Oplog {
                    agent_mode: AgentMode::Durable,
                },
                Some(&prefix),
                None,
                2,
            )
            .await?;
        ensure!(
            resume.is_some() && page == [first.storage_key(), key],
            "wrong type-prefix page"
        );
        Ok(())
    }
    .await;
    db.kill().await;
    outcome
}

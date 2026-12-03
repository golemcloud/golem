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
use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use golem_common::base_model::type_id::TypeId;
use golem_common::config::DbConfig;
use golem_common::model::agent::{AgentMode, OwnedAgentId};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentId, ShardEpoch};
use golem_test_framework::benchmark::{
    Benchmark, BenchmarkError, BenchmarkRecorder, BenchmarkResultValue, ResultKey, RunConfig,
};
use golem_test_framework::components::rdb::{DbInfo, Rdb, docker_postgres::DockerPostgresRdb};
use golem_test_framework::config::benchmark::TestMode;
use golem_worker_executor::services::golem_config::IndexedStoragePostgresConfig;
use golem_worker_executor::storage::indexed::{
    IndexedStorage, IndexedStorageMetaNamespace, IndexedStorageNamespace,
    postgres::PostgresIndexedStorage,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::sync::OnceCell;
use tracing::Level;
use uuid::Uuid;

const OWNERS: usize = 1_000_000;
const ENTRIES: u64 = 10;
const SEEDS: [usize; 4] = [0, 125_000, 187_500, 225_000];
const SERVICE: &str = "postgres-uuidv8";
const ENTITY: &str = "oplog";

pub struct PostgresUuid;

pub struct PostgresContext {
    store: PostgresIndexedStorage,
    db: DockerPostgresRdb,
    sample: AtomicUsize,
    preload_started: AtomicBool,
    preload_complete: OnceCell<()>,
}

fn owner(n: usize) -> OwnedAgentId {
    let (env, within) = (n / 250_000, n % 250_000);
    let tag = SEEDS.partition_point(|start| *start <= within) as u32;
    let hash = blake3::hash(&(n as u64).to_le_bytes());
    let h = u128::from_le_bytes(hash.as_bytes()[..16].try_into().unwrap()) & ((1u128 << 90) - 1);
    OwnedAgentId::new(
        EnvironmentId(Uuid::from_u128(1 + env as u128)),
        &AgentId::from_parts(tag, h),
    )
}

fn namespace(owned_agent_id: OwnedAgentId) -> IndexedStorageNamespace {
    IndexedStorageNamespace::OpLog {
        owned_agent_id,
        agent_mode: AgentMode::Durable,
    }
}

fn sample_error(err: impl std::fmt::Display) -> BenchmarkError {
    BenchmarkError::new("postgres-uuidv8", err)
}

async fn preload(
    store: &PostgresIndexedStorage,
    owners: impl IntoIterator<Item = usize>,
) -> anyhow::Result<()> {
    let pairs: Arc<[(u64, Bytes)]> = (1..=ENTRIES)
        .map(|idx| (idx, Bytes::from(vec![idx as u8; 256])))
        .collect();
    futures::stream::iter(owners)
        .map(|n| {
            let pairs = pairs.clone();
            async move {
                let id = owner(n);
                let key = id.storage_key();
                store
                    .append_many(
                        SERVICE,
                        "preload",
                        ENTITY,
                        &namespace(id),
                        &key,
                        pairs,
                        None,
                    )
                    .await
            }
        })
        .buffer_unordered(16)
        .try_for_each(|()| async { Ok(()) })
        .await?;
    Ok(())
}

#[async_trait]
impl Benchmark for PostgresUuid {
    type BenchmarkContext = PostgresContext;
    type IterationContext = usize;

    fn name() -> &'static str {
        SERVICE
    }
    fn description() -> &'static str {
        "Fenced append, ten-entry read and 1,000-ID prefix scan over ten million entries in Postgres 17."
    }

    async fn create_benchmark_context(
        mode: &TestMode,
        _: Level,
        cluster_size: usize,
        _: bool,
        _: bool,
    ) -> BenchmarkResultValue<PostgresContext> {
        if !matches!(mode, TestMode::Spawned { .. }) || cluster_size != 1 {
            return Err(sample_error(
                "requires an isolated spawned Postgres instance",
            ));
        }
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true") {
            return Err(sample_error(
                "Postgres UUIDv8 measurements require GitHub Actions",
            ));
        }
        let db = DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await;
        let info: DbInfo = db.info();
        let DbConfig::Postgres(config) = info.config("postgres_uuidv8", false) else {
            unreachable!()
        };
        let store = PostgresIndexedStorage::configured(&IndexedStoragePostgresConfig::new(config))
            .await
            .map_err(sample_error)?;
        Ok(PostgresContext {
            store,
            db,
            sample: 0.into(),
            preload_started: false.into(),
            preload_complete: OnceCell::new(),
        })
    }

    async fn create(_: &TestMode, config: RunConfig) -> BenchmarkResultValue<Self> {
        if config.size != OWNERS || config.length != ENTRIES as usize {
            return Err(sample_error("requires size=1000000 length=10"));
        }
        Ok(Self)
    }

    async fn cleanup(context: PostgresContext) -> BenchmarkResultValue {
        drop(context.store);
        context.db.kill().await;
        Ok(())
    }

    async fn setup_iteration(
        &self,
        context: &PostgresContext,
        _: BenchmarkRecorder,
    ) -> BenchmarkResultValue<usize> {
        Ok(context.sample.fetch_add(1, Ordering::Relaxed))
    }

    async fn warmup(&self, _: &PostgresContext, _: &usize) -> BenchmarkResultValue {
        Ok(())
    }

    async fn run(
        &self,
        context: &PostgresContext,
        iteration: &usize,
        recorder: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        // Use the configurable run deadline for population, but never time it. If it fails or
        // is cancelled, the remaining iterations must not read the partially populated store.
        context
            .preload_complete
            .get_or_try_init(|| async {
                if context.preload_started.swap(true, Ordering::Relaxed) {
                    return Err(sample_error("Postgres preload failed or was cancelled"));
                }
                preload(&context.store, 0..OWNERS)
                    .await
                    .map_err(sample_error)
            })
            .await?;
        run_sample(&context.store, *iteration, 1_000, Some(recorder))
            .await
            .map_err(sample_error)
    }

    async fn cleanup_iteration(
        &self,
        _: &PostgresContext,
        _: usize,
        _: BenchmarkRecorder,
    ) -> BenchmarkResultValue {
        Ok(())
    }
}

async fn run_sample(
    store: &PostgresIndexedStorage,
    iteration: usize,
    page_size: u64,
    recorder: Option<BenchmarkRecorder>,
) -> anyhow::Result<()> {
    let target = owner(187_501 + (iteration % 37_499));
    let read_target = owner(250_001 + (iteration % 37_499));
    let read_key = read_target.storage_key();
    let key = target.storage_key();
    let prefix = OwnedAgentId::type_storage_key_prefix(
        target.environment_id,
        TypeId::try_from(3u32).unwrap(),
    );
    let append_ns = namespace(target);
    let read_ns = namespace(read_target);
    let meta = IndexedStorageMetaNamespace::Oplog {
        agent_mode: AgentMode::Durable,
    };
    let epoch = ShardEpoch(1);
    store
        .set_key_epoch(SERVICE, "append", append_ns.clone(), &key, epoch)
        .await?;
    store
        .read(
            SERVICE,
            "warm-read",
            ENTITY,
            read_ns.clone(),
            &read_key,
            1,
            ENTRIES,
        )
        .await?;
    store
        .scan_stable(
            SERVICE,
            "warm-prefix",
            meta.clone(),
            Some(&prefix),
            None,
            page_size,
        )
        .await?;
    let value = vec![0xa5; 256];
    let append_value = value.clone();
    let started = recorder.as_ref().map(|_| Instant::now());
    store
        .append(
            SERVICE,
            "append",
            ENTITY,
            append_ns.clone(),
            &key,
            ENTRIES + 1,
            append_value,
            Some(epoch),
        )
        .await?;
    let append = started.map(|start| start.elapsed());

    let started = recorder.as_ref().map(|_| Instant::now());
    let read = store
        .read(SERVICE, "read", ENTITY, read_ns, &read_key, 1, ENTRIES)
        .await?;
    let read_time = started.map(|start| start.elapsed());

    let started = recorder.as_ref().map(|_| Instant::now());
    let (resume, page) = store
        .scan_stable(SERVICE, "prefix", meta, Some(&prefix), None, page_size)
        .await?;
    let scan = started.map(|start| start.elapsed());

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
        appended.len() == 1 && appended[0].0 == ENTRIES + 1 && appended[0].1 == value,
        "wrong fenced append result"
    );
    ensure!(
        read.len() as u64 == ENTRIES
            && read
                .iter()
                .zip(1..)
                .all(|((id, bytes), expected)| *id == expected
                    && bytes.len() == 256
                    && bytes.iter().all(|b| *b == expected as u8)),
        "wrong point read result"
    );
    ensure!(
        resume.is_some()
            && page.len() as u64 == page_size
            && page.iter().all(|key| key.starts_with(&prefix))
            && page.windows(2).all(|keys| keys[0] < keys[1]),
        "wrong type-prefix page"
    );
    if let (Some(recorder), Some(append), Some(read_time), Some(scan)) =
        (recorder, append, read_time, scan)
    {
        recorder.duration(&ResultKey::primary("fenced-append"), append);
        recorder.duration(&ResultKey::primary("point-read"), read_time);
        recorder.duration(&ResultKey::primary("type-prefix-page"), scan);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    async fn postgres_uuidv8_adapter_contract() -> anyhow::Result<()> {
        let db = DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await;
        let DbConfig::Postgres(config) = db.info().config("postgres_uuidv8_test", false) else {
            unreachable!()
        };
        let outcome = async {
            let store =
                PostgresIndexedStorage::configured(&IndexedStoragePostgresConfig::new(config))
                    .await
                    .map_err(anyhow::Error::msg)?;
            preload(
                &store,
                [1, 187_501, 187_502, 187_507, 225_001, 250_001, 437_501],
            )
            .await?;
            run_sample(&store, 0, 2, None).await
        }
        .await;
        db.kill().await;
        outcome
    }
}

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

use crate::durable_host::authorization::targets::{
    RdbmsEngine, TargetError, rdbms_sql_analysis, rdbms_sql_execution, rdbms_target,
};
use crate::durable_host::durability::{
    ClassifiedHostError, DurabilityHost, GuestTaskContext, HostFailureKind,
};
use crate::durable_host::keyvalue::environment_owner;
use crate::durable_host::rdbms::serialized::RdbmsRequest;
use crate::durable_host::runtime_image::resources::PushResource;
use crate::durable_host::{DurableWorkerCtx, RemoteTransactionHandler};
use crate::services::HasWorker;
use crate::services::oplog::CommitLevel;
use crate::services::rdbms::{DbResult, DbRow, RdbmsType};
use crate::services::rdbms::{RdbmsError, RdbmsService, RdbmsTransactionStatus, RdbmsTypeService};
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use async_trait::async_trait;
use golem_common::model::card::owner::EnvironmentOwnerPattern;
use golem_common::model::card::{
    ClassPermissionTarget, PermissionTarget, RdbmsResourcePattern, RdbmsVerb,
};
use golem_common::model::oplog::{DeniablePair, HostPayloadPair};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestGolemRdbmsRequest, HostRequestNoInput,
    HostResponseGolemRdbmsColumns, HostResponseGolemRdbmsRequest, HostResponseGolemRdbmsResult,
    HostResponseGolemRdbmsResultChunk, HostResponseGolemRdbmsRowCount,
};
use golem_common::model::retry_policy::RetryProperties;
use golem_common::model::{AgentId, OplogIndex, RdbmsPoolKey, RetryContext, TransactionId};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use sqlx::ConnectOptions;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::OnceCell;
use wasmtime::component::{Resource, ResourceTable};
use wasmtime_wasi::IoView;

mod access;
pub(crate) mod drop;
pub mod ignite;
pub mod mysql;
mod ops;
pub mod postgres;
pub(crate) mod recipe;
pub(crate) mod run_again;
pub mod serialized;
pub mod types;

pub(crate) use access::{AlteredStatements, OperationTasks};

/// Close resident transaction protocols before discarding a trapped Store's resource table.
/// This uses the guest Drop terminal, including its recorded outcome during replay; it
/// does not promise that the database rolled the transaction back.
pub async fn cleanup_trapped_transactions<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> anyhow::Result<()> {
    use crate::services::rdbms::{ignite::IgniteType, mysql::MysqlType, postgres::PostgresType};

    // A partially consumed native cursor owns the transaction connection mutex. No guest
    // remains to release it after Store destruction, so discard cursors before finalization.
    discard_trapped_streams::<Ctx, MysqlType>(ctx)?;
    discard_trapped_streams::<Ctx, PostgresType>(ctx)?;
    discard_trapped_streams::<Ctx, IgniteType>(ctx)?;

    drop::cleanup_pending::<Ctx, MysqlType>(ctx).await?;
    drop::cleanup_pending::<Ctx, PostgresType>(ctx).await?;
    drop::cleanup_pending::<Ctx, IgniteType>(ctx).await?;

    enum Transaction {
        Mysql(Resource<RdbmsTransactionEntry<MysqlType>>),
        Postgres(Resource<RdbmsTransactionEntry<PostgresType>>),
        Ignite(Resource<RdbmsTransactionEntry<IgniteType>>),
    }

    let mut transactions = Vec::new();
    for (_, entry) in ctx.table().iter_mut() {
        if let Some(tx) = entry.downcast_ref::<RdbmsTransactionEntry<MysqlType>>() {
            transactions.push((tx.begin_index, Transaction::Mysql(tx.resource()?)));
        } else if let Some(tx) = entry.downcast_ref::<RdbmsTransactionEntry<PostgresType>>() {
            transactions.push((tx.begin_index, Transaction::Postgres(tx.resource()?)));
        } else if let Some(tx) = entry.downcast_ref::<RdbmsTransactionEntry<IgniteType>>() {
            transactions.push((tx.begin_index, Transaction::Ignite(tx.resource()?)));
        }
    }
    transactions.sort_by_key(|(begin, _)| *begin);
    for (begin, transaction) in transactions {
        if !ctx.state.transaction_protocols.contains_key(&begin) {
            continue;
        }
        match transaction {
            Transaction::Mysql(resource) => db_transaction_drop(ctx, resource).await?,
            Transaction::Postgres(resource) => db_transaction_drop(ctx, resource).await?,
            Transaction::Ignite(resource) => db_transaction_drop(ctx, resource).await?,
        }
    }
    anyhow::ensure!(
        ctx.state.transaction_protocols.is_empty(),
        "Trapped Store has a transaction protocol without a resource"
    );
    Ok(())
}

fn discard_trapped_streams<Ctx: WorkerCtx, T: RdbmsType + 'static>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> anyhow::Result<()> {
    let streams: Vec<_> = ctx
        .table()
        .iter_mut()
        .filter_map(|(rep, entry)| entry.is::<RdbmsResultStreamEntry<T>>().then_some(rep))
        .collect();
    for rep in streams {
        ctx.table()
            .delete(Resource::<RdbmsResultStreamEntry<T>>::new_own(rep))?;
    }
    Ok(())
}

fn classify_rdbms_error(error: &RdbmsError) -> HostFailureKind {
    match error {
        RdbmsError::ConnectionFailure(_) => HostFailureKind::Transient,
        RdbmsError::QueryExecutionFailure(_) => HostFailureKind::Transient,
        RdbmsError::QueryParameterFailure(_) => HostFailureKind::Permanent,
        RdbmsError::QueryResponseFailure(_) => HostFailureKind::Permanent,
        RdbmsError::Other(_) => HostFailureKind::Transient,
        RdbmsError::ResourceLost(_) => HostFailureKind::Permanent,
    }
}

/// Builds the retry property bag for an RDBMS host call, populating `verb`,
/// `noun-uri`, `db-type` (e.g. `postgres`, `mysql`, `ignite2`), and the worker-level
/// enrichment so user-defined policies keyed on `db-type` can match.
fn rdbms_retry_properties<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    verb: &str,
    pool_key: &RdbmsPoolKey,
) -> RetryProperties {
    let mut properties = RetryContext::rdbms(verb, pool_key);
    ctx.state.enrich_retry_properties(&mut properties);
    properties
}

// Trait to map RdbmsType to the correct HostPayloadPair types for durability
pub trait RdbmsDurabilityPairs {
    const ENGINE: RdbmsEngine;
    type ConnBeginTransaction: DeniablePair<Req = HostRequestNoInput, Resp = HostResponseGolemRdbmsRowCount>
        + Send
        + Sync
        + 'static;
    type ConnExecute: DeniablePair<Req = HostRequestGolemRdbmsRequest, Resp = HostResponseGolemRdbmsRowCount>
        + Send
        + Sync
        + 'static;
    type ConnQuery: DeniablePair<Req = HostRequestGolemRdbmsRequest, Resp = HostResponseGolemRdbmsResult>
        + Send
        + Sync
        + 'static;
    type ConnQueryStream: DeniablePair<Req = HostRequestNoInput, Resp = HostResponseGolemRdbmsRequest>
        + Send
        + Sync
        + 'static;
    type TxnExecute: DeniablePair<Req = HostRequestGolemRdbmsRequest, Resp = HostResponseGolemRdbmsRowCount>
        + Send
        + Sync
        + 'static;
    type TxnQuery: DeniablePair<Req = HostRequestGolemRdbmsRequest, Resp = HostResponseGolemRdbmsResult>
        + Send
        + Sync
        + 'static;
    type TxnQueryStream: DeniablePair<Req = HostRequestNoInput, Resp = HostResponseGolemRdbmsRequest>
        + Send
        + Sync
        + 'static;
    type StreamGetColumns: HostPayloadPair<Req = HostRequestNoInput, Resp = HostResponseGolemRdbmsColumns>
        + Send
        + Sync
        + 'static;
    type StreamGetNext: HostPayloadPair<Req = HostRequestNoInput, Resp = HostResponseGolemRdbmsResultChunk>
        + Send
        + Sync
        + 'static;
}

const RDBMS_PERMISSION_DENIED: &str = "RDBMS permission denied";

async fn connection_database<'a>(
    engine: RdbmsEngine,
    pool_key: &RdbmsPoolKey,
    database: &'a OnceCell<String>,
) -> Result<&'a String, String> {
    database
        .get_or_try_init(|| resolve_connection_database(engine, pool_key))
        .await
}

async fn resolve_connection_database(
    engine: RdbmsEngine,
    pool_key: &RdbmsPoolKey,
) -> Result<String, String> {
    match engine {
        RdbmsEngine::Mysql => {
            let options = sqlx::mysql::MySqlConnectOptions::from_url(&pool_key.address)
                .map_err(|error| error.to_string())?;
            let database = options.get_database().unwrap_or_default().to_string();
            Ok(database)
        }
        RdbmsEngine::Postgres => {
            let address = pool_key.address.clone();
            // SQLx also resolves query overrides, environment defaults and password files.
            let database = tokio::task::spawn_blocking(move || {
                let options = sqlx::postgres::PgConnectOptions::from_url(&address)
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>(
                    options
                        .get_database()
                        .unwrap_or_else(|| options.get_username())
                        .to_string(),
                )
            })
            .await
            .map_err(|error| error.to_string())??;
            Ok(database)
        }
        // Ignite's thin-client URL has no database path. Its SQL namespace starts at PUBLIC.
        RdbmsEngine::Ignite => Ok("default".to_string()),
    }
}

/// The permission check of a statement, computed outside the Store. `owner` is the agent's
/// environment owner, read in the guest import's first poll.
async fn sql_admission<T>(
    owner: EnvironmentOwnerPattern,
    pool_key: &RdbmsPoolKey,
    database_identity: &OnceCell<String>,
    statement: &str,
    params: &[T::DbValue],
) -> access::Admission
where
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    let worded = |denial: String| access::Admission {
        targets: Err(denial),
        describe_denial: Box::new(|denial| denial),
    };
    let database = match connection_database(T::ENGINE, pool_key, database_identity).await {
        Ok(database) => database.clone(),
        Err(error) => {
            return worded(format!(
                "{RDBMS_PERMISSION_DENIED}: cannot determine connection database: {error}"
            ));
        }
    };
    let schema = match T::ENGINE {
        RdbmsEngine::Mysql => database.as_str(),
        RdbmsEngine::Postgres => "public",
        RdbmsEngine::Ignite => "PUBLIC",
    };
    match rdbms_sql_analysis(owner.clone(), T::ENGINE, &database, schema, statement).and_then(
        |analysis| {
            analysis.validate_parameters(|index| is_builtin_text_parameter::<T>(params, index))?;
            Ok(analysis.targets)
        },
    ) {
        Ok(targets) => access::Admission {
            targets: Ok(targets),
            describe_denial: Box::new(|error| format!("{RDBMS_PERMISSION_DENIED}: {error}")),
        },
        Err(TargetError::SqlNotStaticallyExtractable(reason)) => access::Admission {
            targets: Ok(vec![PermissionTarget::Rdbms(ClassPermissionTarget {
                verb: Some(RdbmsVerb::Unanalyzed),
                owner,
                resource: RdbmsResourcePattern::Database {
                    database: database.clone(),
                },
            })]),
            describe_denial: Box::new(move |error| {
                format!(
                    "{RDBMS_PERMISSION_DENIED}: cannot safely determine SQL targets: {reason}; \
                     unsupported SQL requires an explicitly assigned rdbms unanalyzed grant \
                     on database({database}): {error}"
                )
            }),
        },
        Err(error) => worded(format!(
            "{RDBMS_PERMISSION_DENIED}: cannot safely determine SQL targets: {error}"
        )),
    }
}

/// The permission check of a new transaction: query and mutate on the whole database.
async fn transaction_admission<T>(
    owner: EnvironmentOwnerPattern,
    pool_key: &RdbmsPoolKey,
    database_identity: &OnceCell<String>,
) -> access::Admission
where
    T: RdbmsType + RdbmsDurabilityPairs + 'static,
{
    let targets = match connection_database(T::ENGINE, pool_key, database_identity).await {
        Err(error) => Err(format!(
            "{RDBMS_PERMISSION_DENIED}: cannot determine connection database: {error}"
        )),
        Ok(database) => [RdbmsVerb::Query, RdbmsVerb::Mutate]
            .into_iter()
            .map(|verb| rdbms_target(owner.clone(), verb, database, "*", "*"))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                format!("{RDBMS_PERMISSION_DENIED}: cannot construct database wildcard: {error}")
            }),
    };
    access::Admission {
        targets,
        describe_denial: Box::new(|error| format!("{RDBMS_PERMISSION_DENIED}: {error}")),
    }
}

// Use only for an admitted call, including repair of its recorded Start. A failed
// analysis required explicit Unanalyzed authority at admission and retains the original SQL.
fn execution_statement<T: RdbmsType>(
    engine: RdbmsEngine,
    statement: &str,
    params: &[T::DbValue],
) -> String {
    rdbms_sql_execution(engine, statement, |index| {
        is_builtin_text_parameter::<T>(params, index)
    })
    .unwrap_or_else(|_| statement.to_string())
}

fn is_builtin_text_parameter<T: RdbmsType>(params: &[T::DbValue], index: usize) -> bool {
    index
        .checked_sub(1)
        .and_then(|index| params.get(index))
        .is_some_and(T::is_builtin_text_parameter)
}

async fn open_db_connection<U, Ctx, T>(
    accessor: &access::RdbmsAccessor<U, Ctx>,
    address: String,
) -> anyhow::Result<Result<Resource<RdbmsConnection<T>>, RdbmsError>>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
{
    // Opening is deliberately parse-only. The service (and therefore a socket/pool/client) is
    // created after the first statement has been extracted and admitted. Transactions require an
    // admitted wildcard statement set at begin time; ordinary connections remain fully lazy.
    crate::durable_host::attribution::with_import_access(accessor, |mut access| {
        let ctx = access.get();
        ctx.observe_function_call(T::durability_connection_interface(), "open");
        match RdbmsPoolKey::from(&address) {
            Ok(key) => Ok(Ok(ctx
                .as_wasi_view()
                .table()
                .push_resource(RdbmsConnection::new(key))?)),
            Err(error) => Ok(Err(RdbmsError::ConnectionFailure(error))),
        }
    })
}

async fn db_connection_drop<Ctx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: Resource<RdbmsConnection<T>>,
) -> anyhow::Result<()>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    ctx.observe_function_call(T::durability_connection_interface(), "drop");
    let agent_id = ctx.state.owned_agent_id.agent_id;
    let (pool_key, initialized) = ctx
        .as_wasi_view()
        .table()
        .get::<RdbmsConnection<T>>(&entry)
        .map(|connection| {
            (
                connection.pool_key.clone(),
                connection
                    .initialized
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        })?;

    if initialized {
        let _ = ctx
            .state
            .rdbms_service
            .rdbms_type_service()
            .remove(&pool_key, &agent_id)
            .await;
    }

    ctx.as_wasi_view()
        .table()
        .delete::<RdbmsConnection<T>>(entry)?;
    Ok(())
}

async fn db_result_stream_drop<Ctx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: Resource<RdbmsResultStreamEntry<T>>,
) -> anyhow::Result<()>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
{
    ctx.observe_function_call(T::durability_result_stream_interface(), "drop");

    ctx.as_wasi_view()
        .table()
        .delete::<RdbmsResultStreamEntry<T>>(entry)?;

    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum TransactionTerminal {
    Commit,
    Rollback,
    Drop,
}

/// The terminal of a transaction, as its caller sees it.
struct EndedTransaction {
    result: Result<(), RdbmsError>,
    /// Delivers a commit or rollback result to the guest; a drop has none.
    delivery: Option<crate::durable_host::concurrent::CompletionDelivery>,
    /// The recorded run discarded the result: the guest must not receive it again.
    discarded: bool,
}

/// Runs the selected terminal using the captured transaction, or replays its recorded outcome.
async fn end_transaction<Ctx, T>(
    access: &mut impl crate::durable_host::concurrent::DurableContext<Ctx>,
    tx: RdbmsTransactionEntry<T>,
    terminal: TransactionTerminal,
) -> anyhow::Result<EndedTransaction>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    use crate::durable_host::calls;
    use golem_common::model::oplog::OplogEntry;
    use golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal as Outcome;
    let deliver = terminal != TransactionTerminal::Drop;
    let resource = Resource::<RdbmsTransactionEntry<T>>::new_borrow(
        tx.resource_rep
            .ok_or_else(|| anyhow!("Transaction resource handle was not installed"))?,
    );
    let (service, agent_id) = access.with_ctx(|ctx| {
        (
            ctx.state.rdbms_service.rdbms_type_service(),
            ctx.state.owned_agent_id.agent_id,
        )
    });
    let ended = |result| EndedTransaction {
        result,
        delivery: None,
        discarded: false,
    };
    if matches!(tx.state, RdbmsTransactionState::Closed(_)) {
        return Ok(ended(Ok(())));
    }
    anyhow::ensure!(
        tx.replay_drop.is_none(),
        "Transaction terminal does not match recorded Drop outcome"
    );
    let begin = tx.begin_index;
    // Resolve protocol markers by the scope owner, independent of interleaved transactions.
    let (pre, confirmed) = access.with_ctx(|ctx| {
        let replay_state = &ctx.state.replay_state;
        (
            replay_state
                .transaction_marker(begin, |e| {
                    if terminal == TransactionTerminal::Commit {
                        e.is_pre_commit_remote_transaction(begin)
                    } else {
                        e.is_pre_rollback_remote_transaction(begin)
                    }
                })
                .is_some(),
            replay_state
                .transaction_marker(begin, |e| {
                    if terminal == TransactionTerminal::Commit {
                        e.is_committed_remote_transaction(begin)
                    } else {
                        e.is_rolled_back_remote_transaction(begin)
                    }
                })
                .is_some(),
        )
    });
    if let Some(replayed) =
        calls::replay_transaction_terminal_retained(access, begin, &tx.progress.terminal).await?
    {
        let result = match (terminal, replayed.outcome) {
            (TransactionTerminal::Commit, Outcome::Commit(r))
            | (TransactionTerminal::Rollback, Outcome::Rollback(r))
            | (TransactionTerminal::Drop, Outcome::Drop(r)) => r,
            _ => {
                return Err(anyhow!(
                    "Transaction terminal does not match recorded outcome"
                ));
            }
        };
        let delivery = access.with_ctx(|ctx| {
            ctx.table().get_mut(&resource)?.set_closed();
            Ok::<_, anyhow::Error>(replayed.delivery.filter(|_| deliver).map(|disposition| {
                crate::durable_host::durability::custom_completion_delivery(
                    ctx,
                    begin,
                    Some(disposition),
                )
            }))
        })?;
        return Ok(EndedTransaction {
            result: result.map_err(RdbmsError::from),
            delivery,
            discarded: deliver && replayed.delivery.is_none(),
        });
    }
    let retained_result = tx.progress.result.lock().unwrap().clone();
    let result = if let Some(result) = retained_result {
        result
    } else {
        let result = match tx.state {
            RdbmsTransactionState::Reconstructed(_) if confirmed => Ok(()),
            RdbmsTransactionState::Reconstructed(ref id) if pre => {
                // Never-live replay ends before an incomplete terminal queries the database.
                if access.with_ctx(|ctx| ctx.state.never_live()) {
                    access.publish_direct_replay_tail(begin).await?;
                }
                let status = service
                    .get_transaction_status(&tx.pool_key, &agent_id, id)
                    .await;
                match status {
                    Err(error) => {
                        return retry_transaction_resolution(access, begin, &tx.pool_key, error)
                            .await;
                    }
                    Ok(RdbmsTransactionStatus::InProgress)
                    | Ok(RdbmsTransactionStatus::NotFound)
                        if terminal == TransactionTerminal::Commit =>
                    {
                        return retry_transaction_resolution(
                            access,
                            begin,
                            &tx.pool_key,
                            RdbmsError::ConnectionFailure(
                                "Database transaction outcome is not known".to_string(),
                            ),
                        )
                        .await;
                    }
                    Ok(RdbmsTransactionStatus::InProgress) => {
                        return retry_transaction_resolution(
                            access,
                            begin,
                            &tx.pool_key,
                            RdbmsError::ConnectionFailure(
                                "Database transaction outcome is still pending".to_string(),
                            ),
                        )
                        .await;
                    }
                    Ok(RdbmsTransactionStatus::Committed)
                        if terminal == TransactionTerminal::Commit =>
                    {
                        Ok(())
                    }
                    Ok(RdbmsTransactionStatus::RolledBack | RdbmsTransactionStatus::NotFound)
                        if terminal != TransactionTerminal::Commit =>
                    {
                        Ok(())
                    }
                    _ => Err(rdbms_transaction_lost()),
                }
            }
            RdbmsTransactionState::Reconstructed(_) => Err(rdbms_transaction_lost()),
            RdbmsTransactionState::Open(ref transaction) => {
                let commit = terminal == TransactionTerminal::Commit;
                let retained = tx.progress.native.lock().unwrap().clone();
                let completion = if let Some(retained) = retained {
                    retained
                } else {
                    let transaction = transaction.clone();
                    let prepare = calls::prepare_transaction_terminal(access, begin, commit);
                    let completion = calls::retain_transaction_future(begin, async move {
                        let prepared = if commit {
                            transaction.pre_commit().await
                        } else {
                            transaction.pre_rollback().await
                        };
                        let result = match prepared {
                            Err(error) => return Ok((Err(error), false)),
                            Ok(()) => {
                                prepare.await?;
                                if commit {
                                    transaction.commit().await
                                } else {
                                    transaction.rollback().await
                                }
                            }
                        };
                        let resolve = commit && result.is_err();
                        Ok((result, resolve))
                    });
                    *tx.progress.native.lock().unwrap() = Some(completion.clone());
                    completion
                };
                let (result, resolve) = completion.await?;
                if resolve {
                    return retry_transaction_resolution(
                        access,
                        begin,
                        &tx.pool_key,
                        result.unwrap_err(),
                    )
                    .await;
                }
                result
            }
            RdbmsTransactionState::Closed(_) => unreachable!(),
        };
        *tx.progress.result.lock().unwrap() = Some(result.clone());
        result
    };
    let marker = if result.is_ok() && !confirmed {
        Some(if terminal == TransactionTerminal::Commit {
            OplogEntry::committed_remote_transaction(begin)
        } else {
            OplogEntry::rolled_back_remote_transaction(begin)
        })
    } else {
        None
    };
    let recorded = result.clone().map_err(Into::into);
    let outcome = match terminal {
        TransactionTerminal::Commit => Outcome::Commit(recorded),
        TransactionTerminal::Rollback => Outcome::Rollback(recorded),
        TransactionTerminal::Drop => Outcome::Drop(recorded),
    };
    let delivery = calls::finish_transaction_terminal_retained(
        access,
        begin,
        outcome,
        marker,
        deliver,
        &tx.progress.terminal,
    )
    .await?;
    access.with_ctx(|ctx| {
        ctx.table()
            .get_mut(&resource)
            .map(RdbmsTransactionEntry::set_closed)
    })?;
    let _ = service
        .cleanup_transaction(&tx.pool_key, &agent_id, &tx.transaction_id())
        .await;
    Ok(EndedTransaction {
        result,
        delivery,
        discarded: false,
    })
}

/// The retry context of the outcome resolution of the transaction begun at `begin`.
fn transaction_retry_context<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    begin: OplogIndex,
    pool_key: &RdbmsPoolKey,
) -> crate::durable_host::durability::TaskRetryContext<Ctx> {
    crate::durable_host::durability::TaskRetryContext {
        retry_point: begin,
        retrying_start_index: Some(begin),
        entity_parent_start_index: ctx.entity_parent_start_index(),
        invocation_id: ctx.state.get_current_idempotency_key(),
        environment_state_service: ctx.state.environment_state_service.clone(),
        environment_id: ctx.state.owned_agent_id.environment_id,
        default_retry_policy: golem_common::model::NamedRetryPolicy::default_from_config(
            &ctx.state.config.retry,
        ),
        agent_config_retry_policies: ctx.state.agent_config_retry_policies(),
        runtime_retry_policy_mutations: ctx.state.retry_policy_mutations(),
        max_in_function_retry_delay: ctx.state.config.max_in_function_retry_delay,
        durable_wait: false,
        current_retry_policy_state: None,
        retry_properties: rdbms_retry_properties(ctx, "transaction-status", pool_key),
        worker: ctx.public_state.worker(),
    }
}

async fn retry_transaction_resolution<Ctx: WorkerCtx, R>(
    access: &mut impl crate::durable_host::concurrent::DurableContext<Ctx>,
    begin: OplogIndex,
    pool_key: &RdbmsPoolKey,
    error: RdbmsError,
) -> anyhow::Result<R> {
    // A failed status observation is not a transaction outcome. Leave the scope incomplete,
    // even if policy gives up, so another recovery can still discover a committed transaction.
    let mut retry = access.with_ctx(|ctx| {
        ctx.state.invocation_state_mut().retry_point = begin;
        transaction_retry_context(ctx, begin, pool_key)
    });
    retry.current_retry_policy_state = retry
        .worker
        .get_last_known_status()
        .await
        .current_retry_state
        .get(&begin)
        .cloned();
    let properties = retry.retry_properties.clone();
    let retried = crate::durable_host::durability::try_trigger_host_trap_retry(
        &mut retry,
        anyhow!(error.clone()),
        properties,
    )
    .await;
    let (live, replay_state) =
        access.with_ctx(|ctx| (ctx.is_live(), ctx.state.replay_state.clone()));
    match retried {
        Err(retry) => {
            if !live {
                access.publish_direct_replay_tail(begin).await?;
            }
            Err(retry)
        }
        Ok(()) => {
            if !live {
                replay_state.abandon_replay_for_failure().await?;
                access.with_ctx(|ctx| {
                    ctx.state
                        .authoritative_replay_failure
                        .store(true, std::sync::atomic::Ordering::Release)
                });
            }
            Err(anyhow!(ClassifiedHostError {
                kind: HostFailureKind::Permanent,
                message: format!(
                    "transaction status resolution exhausted at Start {begin}: {error}"
                ),
            }))
        }
    }
}

/// Drops a transaction while the Store is held, for trapped-Store cleanup.
async fn db_transaction_drop<Ctx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: Resource<RdbmsTransactionEntry<T>>,
) -> anyhow::Result<()>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    ctx.observe_function_call(T::durability_transaction_interface(), "drop");
    let tx = ctx.table().get(&entry)?.clone();
    let terminal = *tx.terminal.get_or_init(|| TransactionTerminal::Drop);
    end_transaction::<Ctx, T>(ctx, tx, terminal).await?;
    ctx.table().delete(entry)?;
    Ok(())
}

pub struct RdbmsConnection<T: RdbmsType> {
    pool_key: RdbmsPoolKey,
    // Only the stable database identity is shared; execution namespaces can change per statement.
    database_identity: Arc<OnceCell<String>>,
    /// The connection created its pool. Operations capture the flag when they are issued, so
    /// one that finishes after the guest dropped the connection sets only its own.
    initialized: Arc<std::sync::atomic::AtomicBool>,
    _owner: PhantomData<T>,
}

impl<T: RdbmsType> RdbmsConnection<T> {
    fn new(pool_key: RdbmsPoolKey) -> Self {
        Self {
            pool_key,
            database_identity: Arc::new(OnceCell::new()),
            initialized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            _owner: PhantomData,
        }
    }
}

type OpenedStream<T> =
    Arc<OnceCell<Arc<dyn crate::services::rdbms::DbResultStream<T> + Send + Sync>>>;

#[derive(Clone)]
struct StreamTransaction {
    rep: u32,
    begin_index: OplogIndex,
}

#[derive(Clone)]
pub struct RdbmsResultStreamEntry<T: RdbmsType + 'static> {
    request: RdbmsRequest<T>,
    executable_statement: String,
    /// The stream was reconstructed in replay and has no cursor.
    lost: bool,
    /// The cursor, opened by the stream's first read. Clones of the entry share it.
    opened: OpenedStream<T>,
    /// Retains the original transaction identity across table entry removal and rep reuse.
    transaction: Option<StreamTransaction>,
    begin_index: OplogIndex,
}

impl<T: RdbmsType + 'static> RdbmsResultStreamEntry<T> {
    fn new(
        request: RdbmsRequest<T>,
        lost: bool,
        transaction: Option<StreamTransaction>,
        begin_index: OplogIndex,
        engine: RdbmsEngine,
    ) -> Self {
        Self {
            executable_statement: execution_statement::<T>(
                engine,
                &request.statement,
                &request.params,
            ),
            request,
            lost,
            opened: Arc::new(OnceCell::new()),
            transaction,
            begin_index,
        }
    }
}

fn rdbms_stream_lost() -> RdbmsError {
    RdbmsError::ResourceLost("Database result stream was lost during reconstruction".to_string())
}

fn rdbms_transaction_lost() -> RdbmsError {
    RdbmsError::ResourceLost("Database transaction is no longer available".to_string())
}

type NativeTransactionCompletion =
    crate::durable_host::calls::TransactionFuture<(Result<(), RdbmsError>, bool)>;

#[derive(Default)]
struct TransactionProgress {
    terminal: crate::durable_host::calls::TransactionTerminalProgress,
    result: std::sync::Mutex<Option<Result<(), RdbmsError>>>,
    native: std::sync::Mutex<Option<NativeTransactionCompletion>>,
}

#[derive(Clone)]
pub struct RdbmsTransactionEntry<T: RdbmsType + 'static> {
    pool_key: RdbmsPoolKey,
    database_identity: Arc<OnceCell<String>>,
    state: RdbmsTransactionState<T>,
    begin_index: OplogIndex,
    persisted: bool,
    replay_drop:
        Option<Arc<std::sync::Mutex<Option<crate::durable_host::concurrent::ReplayCallHandle>>>>,
    /// Chosen before the terminal import's first await, independently of task scheduling.
    terminal: Arc<std::sync::OnceLock<TransactionTerminal>>,
    /// Selected waits and effects remain resumable after physical Store disposal.
    progress: Arc<TransactionProgress>,
    /// A detached terminal task retains the entry until cleanup can find its protocol.
    dropped: Arc<std::sync::atomic::AtomicBool>,
    // ResourceTable iteration exposes values without handles. Retain the handle so
    // host cleanup can invoke the typed Drop path without allocating another slot.
    resource_rep: Option<u32>,
}

impl<T: RdbmsType + 'static> RdbmsTransactionEntry<T> {
    fn new(
        pool_key: RdbmsPoolKey,
        state: RdbmsTransactionState<T>,
        begin_index: OplogIndex,
        persisted: bool,
    ) -> Self {
        Self {
            pool_key,
            database_identity: Arc::new(OnceCell::new()),
            state,
            begin_index,
            persisted,
            replay_drop: None,
            terminal: Arc::new(std::sync::OnceLock::new()),
            progress: Arc::new(TransactionProgress::default()),
            dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            resource_rep: None,
        }
    }

    fn resource(&self) -> anyhow::Result<Resource<Self>> {
        Ok(Resource::new_own(self.resource_rep.ok_or_else(|| {
            anyhow!("Transaction resource handle was not installed")
        })?))
    }

    fn set_closed(&mut self) {
        match &self.state {
            RdbmsTransactionState::Open(transaction) => {
                self.state = RdbmsTransactionState::Closed(transaction.deref().transaction_id())
            }
            RdbmsTransactionState::Closed(_) => (),
            RdbmsTransactionState::Reconstructed(id) => {
                self.state = RdbmsTransactionState::Closed(id.clone())
            }
        }
    }

    fn transaction_id(&self) -> TransactionId {
        match &self.state {
            RdbmsTransactionState::Open(transaction) => transaction.deref().transaction_id(),
            RdbmsTransactionState::Closed(id) => id.clone(),
            RdbmsTransactionState::Reconstructed(id) => id.clone(),
        }
    }
}

#[derive(Clone)]
pub enum RdbmsTransactionState<T: RdbmsType + 'static> {
    Open(Arc<dyn crate::services::rdbms::DbTransaction<T> + Send + Sync>),
    /// Recorded outputs are replayable, but there is no resident connection. A prepared
    /// commit may still have succeeded; its outcome must be resolved separately.
    Reconstructed(TransactionId),
    Closed(TransactionId),
}

fn get_db_transaction<Ctx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: &Resource<RdbmsTransactionEntry<T>>,
) -> Result<
    (
        RdbmsPoolKey,
        Arc<dyn crate::services::rdbms::DbTransaction<T> + Send + Sync>,
    ),
    RdbmsError,
>
where
    Ctx: WorkerCtx,
    T: RdbmsType + 'static,
{
    let transaction_entry = ctx
        .as_wasi_view()
        .table()
        .get::<RdbmsTransactionEntry<T>>(entry)
        .map_err(RdbmsError::other_response_failure)?
        .clone();

    match transaction_entry.state {
        RdbmsTransactionState::Open(transaction) => Ok((transaction_entry.pool_key, transaction)),
        RdbmsTransactionState::Reconstructed(_) => Err(rdbms_transaction_lost()),
        RdbmsTransactionState::Closed(_) => {
            Err(RdbmsError::other_response_failure("Transaction is closed"))
        }
    }
}

trait FromRdbmsValue<T>: Sized {
    fn from(value: T, resource_table: &mut ResourceTable) -> Result<Self, String>;
}

fn to_db_values<T, P>(
    values: Vec<P>,
    resource_table: &mut ResourceTable,
) -> Result<Vec<T::DbValue>, String>
where
    T: RdbmsType + 'static,
    T::DbValue: FromRdbmsValue<P>,
{
    let mut result: Vec<T::DbValue> = Vec::with_capacity(values.len());
    for value in values {
        let v: T::DbValue = FromRdbmsValue::from(value, resource_table)?;
        result.push(v);
    }
    Ok(result)
}

struct RdbmsRemoteTransactionHandler<T: RdbmsType> {
    pool_key: RdbmsPoolKey,
    agent_id: AgentId,
    rdbms_service: Arc<dyn RdbmsService>,
    _owner: PhantomData<T>,
}

impl<T> RdbmsRemoteTransactionHandler<T>
where
    T: RdbmsType + Send + Sync + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    fn new(
        pool_key: RdbmsPoolKey,
        agent_id: AgentId,
        rdbms_service: Arc<dyn RdbmsService>,
    ) -> Self {
        Self {
            pool_key,
            agent_id,
            rdbms_service,
            _owner: PhantomData,
        }
    }

    async fn get_transaction_status(
        &self,
        transaction_id: &TransactionId,
    ) -> Result<RdbmsTransactionStatus, RdbmsError> {
        self.rdbms_service
            .rdbms_type_service()
            .get_transaction_status(&self.pool_key, &self.agent_id, transaction_id)
            .await
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<T> RemoteTransactionHandler<RdbmsTransactionState<T>, RdbmsError>
    for RdbmsRemoteTransactionHandler<T>
where
    T: RdbmsType + Send + Sync + 'static,
    dyn RdbmsService: RdbmsTypeService<T>,
{
    async fn create_new(&self) -> Result<(TransactionId, RdbmsTransactionState<T>), RdbmsError> {
        let transaction = self
            .rdbms_service
            .deref()
            .rdbms_type_service()
            .begin_transaction(&self.pool_key, &self.agent_id)
            .await?;

        let transaction_id = transaction.transaction_id();

        Ok((transaction_id, RdbmsTransactionState::Open(transaction)))
    }

    async fn create_replay(
        &self,
        transaction_id: &TransactionId,
    ) -> Result<(TransactionId, RdbmsTransactionState<T>), RdbmsError> {
        Ok((
            transaction_id.clone(),
            RdbmsTransactionState::Reconstructed(transaction_id.clone()),
        ))
    }

    async fn is_committed(&self, transaction_id: &TransactionId) -> Result<bool, RdbmsError> {
        let transaction_status = self.get_transaction_status(transaction_id).await?;
        Ok(transaction_status == RdbmsTransactionStatus::Committed)
    }

    async fn is_rolled_back(&self, transaction_id: &TransactionId) -> Result<bool, RdbmsError> {
        let transaction_status = self.get_transaction_status(transaction_id).await?;
        // if transaction is not found, it is considered as rolled back
        Ok(transaction_status == RdbmsTransactionStatus::RolledBack
            || transaction_status == RdbmsTransactionStatus::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::rdbms::postgres::PostgresType;
    use golem_common::model::oplog::payload::types::SerializableRdbmsError;
    use test_r::test;

    #[test]
    fn sql_execution_derivation_preserves_the_recorded_guest_statement() {
        let statement = "SELECT now(), 'allowed'::regclass /* keep */";
        let request = RdbmsRequest::<PostgresType>::new(
            RdbmsPoolKey::from("postgres://user@localhost/postgres").unwrap(),
            statement.to_string(),
            vec![],
            None,
        );
        let stream = RdbmsResultStreamEntry::new(
            request,
            false,
            None,
            OplogIndex::INITIAL,
            RdbmsEngine::Postgres,
        );
        assert_eq!(stream.request.statement, statement);
        assert_eq!(
            stream.executable_statement,
            "SELECT pg_catalog.now(), E'public.allowed'::pg_catalog.regclass /* keep */"
        );
        let serialized: golem_common::model::oplog::types::SerializableRdbmsRequest =
            stream.request.into();
        assert_eq!(serialized.statement, statement);
        let unsupported = "SELECT untrusted(now()) /* original fallback */";
        assert_eq!(
            execution_statement::<PostgresType>(RdbmsEngine::Postgres, unsupported, &[]),
            unsupported
        );
    }

    #[test]
    fn sql_trusted_dispatch_admission_and_execution_require_actual_builtin_text_parameters() {
        use crate::services::rdbms::postgres::types::{Composite, DbValue, Domain};
        use golem_common::model::card::owner::EnvironmentOwnerPattern;

        for sql in [
            "SELECT now(), $1::regclass",
            "SELECT $1::uuid",
            "SELECT 1 AS found WHERE to_regclass($1) IS NOT NULL",
            "SELECT $1, pg_catalog.to_regclass($1)",
        ] {
            let analysis = rdbms_sql_analysis(
                EnvironmentOwnerPattern::parse("a@b.com/app/prod").unwrap(),
                RdbmsEngine::Postgres,
                "db",
                "public",
                sql,
            )
            .unwrap();
            let text = vec![DbValue::Text("allowed".to_string())];
            assert!(
                analysis
                    .validate_parameters(|index| is_builtin_text_parameter::<PostgresType>(
                        &text, index
                    ))
                    .is_ok()
            );
            assert_ne!(
                execution_statement::<PostgresType>(RdbmsEngine::Postgres, sql, &text),
                sql
            );
            let request = RdbmsRequest::<PostgresType>::new(
                RdbmsPoolKey::from("postgres://user@localhost/postgres").unwrap(),
                sql.to_string(),
                text.clone(),
                None,
            );
            let stream = RdbmsResultStreamEntry::new(
                request,
                false,
                None,
                OplogIndex::INITIAL,
                RdbmsEngine::Postgres,
            );
            assert_eq!(stream.request.params, text);
            let serialized: golem_common::model::oplog::types::SerializableRdbmsRequest =
                stream.request.into();
            assert_eq!(serialized.statement, sql);
            for params in [
                vec![],
                vec![DbValue::Null],
                vec![DbValue::Int4(1)],
                vec![DbValue::Array(text.clone())],
                vec![DbValue::Composite(Composite::new(
                    "public.payload".to_string(),
                    text.clone(),
                ))],
                vec![DbValue::Domain(Box::new(Domain::new(
                    "public.payload".to_string(),
                    text[0].clone(),
                )))],
            ] {
                assert!(matches!(
                    analysis.validate_parameters(
                        |index| is_builtin_text_parameter::<PostgresType>(&params, index)
                    ),
                    Err(TargetError::SqlNotStaticallyExtractable(_))
                ));
                assert_eq!(
                    execution_statement::<PostgresType>(RdbmsEngine::Postgres, sql, &params),
                    sql
                );
                let request = RdbmsRequest::<PostgresType>::new(
                    RdbmsPoolKey::from("postgres://user@localhost/postgres").unwrap(),
                    sql.to_string(),
                    params,
                    None,
                );
                let stream = RdbmsResultStreamEntry::new(
                    request,
                    false,
                    None,
                    OplogIndex::INITIAL,
                    RdbmsEngine::Postgres,
                );
                assert_eq!(stream.executable_statement, sql);
                assert_eq!(stream.request.statement, sql);
            }
        }
        assert!(!is_builtin_text_parameter::<PostgresType>(
            &[DbValue::Text("x".to_string())],
            0
        ));
        assert!(!is_builtin_text_parameter::<PostgresType>(
            &[DbValue::Text("x".to_string())],
            2
        ));
    }

    #[test]
    fn resource_loss_is_typed_and_permanent() {
        for error in [rdbms_transaction_lost(), rdbms_stream_lost()] {
            assert_eq!(classify_rdbms_error(&error), HostFailureKind::Permanent);
            let serialized: SerializableRdbmsError = error.clone().into();
            assert!(matches!(
                serialized,
                SerializableRdbmsError::ResourceLost(_)
            ));
            assert_eq!(RdbmsError::from(serialized), error);
            assert!(matches!(
                crate::preview2::golem::rdbms::postgres::Error::from(error),
                crate::preview2::golem::rdbms::postgres::Error::ResourceLost(_)
            ));
        }
        assert_eq!(
            classify_rdbms_error(&RdbmsError::ConnectionFailure("unavailable".into())),
            HostFailureKind::Transient
        );
    }
}

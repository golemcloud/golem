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

use crate::durable_host::DurabilityHost;
use crate::durable_host::concurrent::{
    AccessClaimOptions, CallReplayOutcome, Cancellable, DeferredCallReplayOutcome,
    DurableCallSession, NotCancellable, reserve_invocation_id_before_await,
};
use crate::durable_host::p3::{DurableP3, DurableP3View};
use crate::durable_host::replay_state::HostInternalCalls;
use crate::durable_host::suspendable_wait::{
    ParkOutcome, WaitBound, ephemeral_sleep_too_long_error, wait_for_ready,
};
use crate::workerctx::WorkerCtx;
use futures::executor::block_on;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::host_functions::{
    P3MonotonicClockGetResolution, P3MonotonicClockNow, P3MonotonicClockWaitFor,
    P3MonotonicClockWaitUntil, P3SystemClockGetResolution, P3SystemClockNow,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestMonotonicClockDuration, HostRequestMonotonicClockTimestamp,
    HostRequestNoInput, HostResponseMonotonicClockTimestamp, HostResponseP3MonotonicClockUnit,
    HostResponseWallClock,
};
use std::time::Duration;
use wasmtime::component::Accessor;
use wasmtime_wasi::clocks::WasiClocksView;
use wasmtime_wasi::p3::bindings::clocks::{monotonic_clock, system_clock, types};

impl<Ctx: WorkerCtx> types::Host for DurableP3View<'_, Ctx> {}

impl<Ctx: WorkerCtx> system_clock::Host for DurableP3View<'_, Ctx> {
    async fn now(&mut self) -> wasmtime::Result<system_clock::Instant> {
        let ctx = self.0.durable_ctx_mut();
        let result = DurableCallSession::<P3SystemClockNow, NotCancellable>::invoke(
            ctx,
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
            async |ctx| -> wasmtime::Result<_> {
                let result = {
                    let mut view = ctx.as_wasi_view();
                    system_clock::Host::now(&mut view.clocks()).await?
                };
                Ok(HostResponseWallClock {
                    time: crate::wasi_oplog::time::record_instant(result),
                })
            },
        )
        .await?;

        Ok(crate::wasi_oplog::time::replay_instant(result.time))
    }

    async fn get_resolution(&mut self) -> wasmtime::Result<types::Duration> {
        let ctx = self.0.durable_ctx_mut();
        let result = DurableCallSession::<P3SystemClockGetResolution, NotCancellable>::invoke(
            ctx,
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
            async |ctx| -> wasmtime::Result<_> {
                let nanos = {
                    let mut view = ctx.as_wasi_view();
                    system_clock::Host::get_resolution(&mut view.clocks()).await?
                };
                Ok(HostResponseMonotonicClockTimestamp { nanos })
            },
        )
        .await?;

        Ok(result.nanos)
    }
}

impl<Ctx: WorkerCtx> monotonic_clock::Host for DurableP3View<'_, Ctx> {
    async fn now(&mut self) -> wasmtime::Result<monotonic_clock::Mark> {
        let ctx = self.0.durable_ctx_mut();
        let result = DurableCallSession::<P3MonotonicClockNow, NotCancellable>::invoke(
            ctx,
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
            async |ctx| -> wasmtime::Result<_> {
                let nanos = {
                    let mut view = ctx.as_wasi_view();
                    monotonic_clock::Host::now(&mut view.clocks()).await?
                };
                Ok(HostResponseMonotonicClockTimestamp { nanos })
            },
        )
        .await?;

        Ok(result.nanos)
    }

    async fn get_resolution(&mut self) -> wasmtime::Result<types::Duration> {
        let ctx = self.0.durable_ctx_mut();
        let result = DurableCallSession::<P3MonotonicClockGetResolution, NotCancellable>::invoke(
            ctx,
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
            async |ctx| -> wasmtime::Result<_> {
                let nanos = {
                    let mut view = ctx.as_wasi_view();
                    monotonic_clock::Host::get_resolution(&mut view.clocks()).await?
                };
                Ok(HostResponseMonotonicClockTimestamp { nanos })
            },
        )
        .await?;

        Ok(result.nanos)
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> monotonic_clock::HostWithStore<U> for DurableP3<Ctx> {
    async fn wait_until(
        store: &Accessor<U, Self>,
        when: monotonic_clock::Mark,
    ) -> wasmtime::Result<()> {
        reserve_invocation_id_before_await(store, super::durable_worker_ctx::<Ctx, U>)?;
        // The call is started before the first await, so a guest that drops the wait at any
        // point finds its `Start` recorded or claimed.
        let wait = DurableCallSession::<P3MonotonicClockWaitUntil, Cancellable>::start_access(
            store,
            super::durable_worker_ctx::<Ctx, U>,
            HostRequestMonotonicClockTimestamp { nanos: when },
            DurableFunctionType::ReadLocal,
        )
        .await?;
        // A timer must return STARTED even when its deadline has passed. An inline live
        // delivery followed by a direct host call can deadlock replay when that call holds
        // the Store before the replayed timer reaches its guest-delivery boundary.
        tokio::task::yield_now().await;
        let wait = if wait.is_live() {
            wait
        } else {
            match wait
                .replay_access(store, super::durable_worker_ctx::<Ctx, U>)
                .await?
            {
                CallReplayOutcome::Replayed(_) => return Ok(()),
                CallReplayOutcome::Incomplete(wait) => wait,
            }
        };
        wait.run_live_action_access(store, super::durable_worker_ctx::<Ctx, U>, async || {
            wait_until_live::<U, Ctx>(store, when).await?;
            Ok::<_, wasmtime::Error>(HostResponseP3MonotonicClockUnit {})
        })
        .await
        .map(|_| ())
    }

    async fn wait_for(
        store: &Accessor<U, Self>,
        how_long: types::Duration,
    ) -> wasmtime::Result<()> {
        // The outer session owns cancellation throughout deadline reconstruction, including
        // after the internal read completed but before the timer started waiting. On replay, a
        // recorded `Cancelled` makes the claim drain the records of the internal read, which a
        // parked wait never makes again.
        let wait =
            DurableCallSession::<P3MonotonicClockWaitFor, Cancellable>::start_access_with_options(
                store,
                super::durable_worker_ctx::<Ctx, U>,
                DurableFunctionType::ReadLocal,
                AccessClaimOptions {
                    host_internal_calls: HostInternalCalls::ClaimedAfterResolution,
                    abandon_incomplete_host_internal_calls: store.with(|mut access| {
                        super::durable_worker_ctx::<Ctx, U>(access.data_mut())
                            .parks_incomplete_tool_guest_replay()
                    }),
                    ..Default::default()
                },
                HostRequestMonotonicClockDuration {
                    duration_in_nanos: how_long,
                },
            )
            .await?;
        let owner = wait.host_internal_owner();
        let (mut wait, replayed) = if wait.is_live() {
            (Some(wait), None)
        } else {
            // Resolve the outer call first: cancellation can precede the internal read, and
            // incomplete replay must own a live cancellation guard before a child can park.
            match wait
                .replay_access_deferred(store, super::durable_worker_ctx::<Ctx, U>)
                .await?
            {
                DeferredCallReplayOutcome::Replayed(response, delivery) => {
                    (None, Some((response, delivery)))
                }
                DeferredCallReplayOutcome::Incomplete(wait) => (Some(wait), None),
            }
        };
        let now =
            DurableCallSession::<P3MonotonicClockNow, Cancellable>::invoke_host_internal_access(
                store,
                super::durable_worker_ctx::<Ctx, U>,
                owner,
                replayed.is_some(),
                HostRequestNoInput {},
                None,
                DurableFunctionType::ReadLocal,
                async || {
                    let nanos = current_monotonic_now::<U, Ctx>(store)?;
                    Ok::<_, wasmtime::Error>(HostResponseMonotonicClockTimestamp { nanos })
                },
            )
            .await;
        let now = match now {
            Ok(now) => now,
            Err(error) => {
                if let Some(wait) = &mut wait {
                    wait.abandon_for_trap();
                }
                if let Some((_, delivery)) = replayed {
                    delivery.suppress();
                }
                return Err(error);
            }
        };
        let when = now.nanos.saturating_add(how_long);

        // Yield after reconstructing the deadline, not before reading the clock: the timer
        // keeps its original deadline while live and replay both use deferred guest delivery.
        tokio::task::yield_now().await;
        if let Some((_, delivery)) = replayed {
            if delivery.is_replay_discarded() {
                std::future::pending::<()>().await;
            }
            delivery.deliver_at_accessor_terminal(store).await?;
            return Ok(());
        }
        wait.expect("an incomplete wait retains its session")
            .run_live_action_access(store, super::durable_worker_ctx::<Ctx, U>, async || {
                wait_until_live::<U, Ctx>(store, when).await?;
                Ok::<_, wasmtime::Error>(HostResponseP3MonotonicClockUnit {})
            })
            .await
            .map(|_| ())
    }
}

async fn wait_until_live<U: Send + 'static, Ctx: WorkerCtx>(
    store: &Accessor<U, DurableP3<Ctx>>,
    when: monotonic_clock::Mark,
) -> wasmtime::Result<()> {
    let runtime = store.with(|mut access| {
        let ctx = super::expect_ctx::<Ctx, U>(access.data_mut()).durable_ctx_mut();
        (ctx.agent_mode() == AgentMode::Durable && !ctx.state.durability_is_suppressed())
            .then(|| ctx.runtime_suspension.clone())
            .flatten()
    });
    if let Some(runtime) = runtime {
        let remaining = remaining_duration(current_monotonic_now::<U, Ctx>(store)?, when);
        let deadline = std::time::Instant::now() + remaining;
        let activity = store
            .runtime_activity()
            .and_then(|id| runtime.timer(id, deadline))
            .ok_or_else(|| wasmtime::Error::msg("timer runtime activity is not registered"))?;
        let interrupt = store.with(|mut access| {
            super::expect_ctx::<Ctx, U>(access.data_mut())
                .durable_ctx_mut()
                .create_interrupt_signal()
        });
        return activity
            .wait(tokio::time::sleep_until(deadline.into()), interrupt)
            .await
            .map_err(|kind| wasmtime::Error::from_anyhow(kind.into()));
    }
    let (mode, max_sleep, remaining, interrupt) = store.with(|mut access| {
        let ctx = super::expect_ctx::<Ctx, U>(access.data_mut()).durable_ctx_mut();
        let now = block_on(monotonic_clock::Host::now(&mut ctx.as_wasi_view().clocks()))?;
        let remaining = remaining_duration(now, when);
        let interrupt = ctx.create_interrupt_signal();
        Ok::<_, wasmtime::Error>((
            ctx.agent_mode(),
            ctx.state.config.suspend.ephemeral_max_sleep,
            remaining,
            interrupt,
        ))
    })?;

    let outcome = wait_for_ready(
        mode,
        max_sleep,
        WaitBound::Remaining(remaining),
        interrupt,
        tokio::time::sleep(remaining),
    )
    .await;

    match outcome {
        ParkOutcome::Ready => Ok(()),
        ParkOutcome::Interrupted(kind) => Err(wasmtime::Error::from_anyhow(kind.into())),
        ParkOutcome::EphemeralTooLong {
            requested_nanos,
            max_nanos,
        } => Err(ephemeral_sleep_too_long_error(requested_nanos, max_nanos)),
    }
}

fn current_monotonic_now<U: Send + 'static, Ctx: WorkerCtx>(
    store: &Accessor<U, DurableP3<Ctx>>,
) -> wasmtime::Result<monotonic_clock::Mark> {
    store.with(|mut access| {
        let ctx = super::expect_ctx::<Ctx, U>(access.data_mut()).durable_ctx_mut();
        block_on(monotonic_clock::Host::now(&mut ctx.as_wasi_view().clocks()))
    })
}

fn remaining_duration(now: monotonic_clock::Mark, when: monotonic_clock::Mark) -> Duration {
    Duration::from_nanos(when.saturating_sub(now))
}

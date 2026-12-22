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

use crate::durable_host::io::recipe::PollableOrigin;
use crate::durable_host::runtime_image::resources::PushResource;
use futures::{FutureExt, executor::block_on};
use wasmtime::component::{Accessor, HasSelf, Resource};

use crate::durable_host::concurrent::{DurableCallSession, NotCancellable};
use crate::durable_host::{DurabilityHost, DurableWorkerCtx};
use crate::preview2::p2_monotonic_clock::wasi::clocks0_2_6::monotonic_clock::{
    Duration, Host, HostWithStore, Instant, Pollable,
};
use crate::services::HasWorker;
use crate::services::oplog::CommitLevel;
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::{
    DurableFunctionType, HostRequestMonotonicClockDuration, HostRequestNoInput,
    HostResponseMonotonicClockTimestamp, host_functions,
};
use wasmtime_wasi::clocks::WasiClocksView as _;
use wasmtime_wasi::p2::bindings::clocks::monotonic_clock::Host as WasiMonotonicClockHost;

/// The deadline that a clock pollable waits on, as the parent of the pollable. No guest handle
/// names it; the pollable recipe makes it again.
struct TimerDeadline(std::time::Instant);

impl crate::durable_host::runtime_image::resources::InternalResource for TimerDeadline {}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl wasmtime_wasi::Pollable for TimerDeadline {
    async fn ready(&mut self) {
        if self.0 > std::time::Instant::now() {
            tokio::time::sleep_until(self.0.into()).await;
        }
    }
}

pub(crate) fn subscribe_timer<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    when: Instant,
) -> wasmtime::Result<Resource<Pollable>> {
    let now = {
        let mut view = ctx.as_wasi_view();
        block_on(WasiMonotonicClockHost::now(&mut view.clocks()))?
    };
    let remaining = std::time::Duration::from_nanos(when.saturating_sub(now));
    let Some(deadline) = std::time::Instant::now().checked_add(remaining) else {
        let mut view = ctx.as_wasi_view();
        let pollable = block_on(WasiMonotonicClockHost::subscribe_instant(
            &mut view.clocks(),
            when,
        ))?;
        ctx.state
            .pollable_origins
            .insert(pollable.rep(), PollableOrigin::Timer(when));
        return Ok(pollable);
    };
    let parent = ctx.table().push_internal(TimerDeadline(deadline))?;
    let pollable = wasmtime_wasi::subscribe(ctx.table(), parent, Some(deadline))?;
    if remaining.is_zero() {
        ctx.table()
            .get_mut(&pollable)?
            .set_yield_on_immediate_return(true);
    }
    ctx.state
        .p2_timer_deadlines
        .insert(pollable.rep(), deadline);
    ctx.state
        .pollable_origins
        .insert(pollable.rep(), PollableOrigin::Timer(when));
    Ok(pollable)
}

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {
    async fn now(&mut self) -> anyhow::Result<Instant> {
        let handle =
            DurableCallSession::<host_functions::MonotonicClockNow, NotCancellable>::start(
                self,
                HostRequestNoInput {},
                DurableFunctionType::ReadLocal,
            )
            .await?;
        #[cfg(any(test, feature = "test-utils"))]
        if handle.is_live()
            && let Err(interrupt) = self
                .owner_execution
                .test_after_monotonic_clock_start()
                .await
        {
            let mut handle = handle;
            handle.abandon_for_trap();
            return Err(interrupt.into());
        }
        let result = handle
            .run(self, async |ctx| -> wasmtime::Result<_> {
                let mut view = ctx.as_wasi_view();
                let nanos = WasiMonotonicClockHost::now(&mut view.clocks()).await?;
                Ok(HostResponseMonotonicClockTimestamp { nanos })
            })
            .await?;
        Ok(result.nanos)
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn resolution(accessor: &Accessor<U, Self>) -> anyhow::Result<Duration> {
        let result = DurableCallSession::<
            host_functions::MonotonicClockResolution,
            NotCancellable,
        >::invoke_access(
            accessor,
            accessor.getter(),
            HostRequestNoInput {},
            DurableFunctionType::ReadLocal,
            async || {
                Ok::<_, anyhow::Error>(HostResponseMonotonicClockTimestamp {
                    nanos: current_monotonic_resolution(accessor)?,
                })
            },
        )
        .await?;

        Ok(result.nanos)
    }

    async fn subscribe_instant(
        accessor: &Accessor<U, Self>,
        when: Instant,
    ) -> anyhow::Result<Resource<Pollable>> {
        Ok(accessor.with(|mut access| {
            let ctx = access.get();
            ctx.observe_function_call("monotonic_clock", "subscribe_instant");
            subscribe_timer(ctx, when)
        })?)
    }

    async fn subscribe_duration(
        accessor: &Accessor<U, Self>,
        duration_in_nanos: Duration,
    ) -> anyhow::Result<Resource<Pollable>> {
        let now = DurableCallSession::<
            host_functions::MonotonicClockSubscribeDuration,
            NotCancellable,
        >::invoke_access(
            accessor,
            accessor.getter(),
            HostRequestMonotonicClockDuration { duration_in_nanos },
            DurableFunctionType::ReadLocal,
            async || {
                Ok::<_, anyhow::Error>(HostResponseMonotonicClockTimestamp {
                    nanos: current_monotonic_time(accessor)?,
                })
            },
        )
        .await?;

        let worker = accessor.with(|mut access| access.get().public_state.worker().clone());
        worker
            .commit_oplog_and_update_state(CommitLevel::DurableOnly)
            .await?;
        let when = now.nanos.saturating_add(duration_in_nanos);
        Ok(accessor.with(|mut access| subscribe_timer(access.get(), when))?)
    }
}

fn current_monotonic_time<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> wasmtime::Result<Instant> {
    accessor.with(|mut access| {
        let mut view = access.get().as_wasi_view();
        WasiMonotonicClockHost::now(&mut view.clocks())
            .now_or_never()
            .expect("the WASI monotonic clock must be immediately ready")
    })
}

fn current_monotonic_resolution<U: Send + 'static, Ctx: WorkerCtx>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
) -> wasmtime::Result<Duration> {
    accessor.with(|mut access| {
        let mut view = access.get().as_wasi_view();
        WasiMonotonicClockHost::resolution(&mut view.clocks())
            .now_or_never()
            .expect("the WASI monotonic clock must be immediately ready")
    })
}

#[cfg(test)]
mod tests {
    use super::TimerDeadline;
    use futures::FutureExt;
    use std::time::{Duration, Instant};
    use test_r::test;
    use wasmtime_wasi::Pollable;

    #[test]
    async fn past_timer_ready_is_immediate_even_without_cooperative_budget() {
        tokio::spawn(async {
            for _ in 0..1024 {
                if tokio::task::consume_budget().now_or_never().is_none() {
                    break;
                }
            }
            let now = Instant::now();
            assert!(
                tokio::time::sleep_until(now.into())
                    .now_or_never()
                    .is_none()
            );
            assert!(TimerDeadline(now).ready().now_or_never().is_some());
            assert!(
                TimerDeadline(now - Duration::from_secs(1))
                    .ready()
                    .now_or_never()
                    .is_some()
            );
        })
        .await
        .unwrap();
    }
}

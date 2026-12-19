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

use super::*;
use golem_common::model::oplog::ReplayStep;
use golem_common::model::oplog::payload::public_egress::host_request_to_public_value;
impl<Pair: HostPayloadPair, P: DropPolicy> DurableCallSession<Pair, P> {
    /// Begins a durable call.
    ///
    /// Observes the function call, applies admission and the read-only side-effect guard, and
    /// drains pending replay events. Then, (live) upload the request and append the eager host-call
    /// `Start`, or (replay) claim the next host-call `Start` and register a resolver receiver for it.
    pub(crate) async fn start<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
    ) -> wasmtime::Result<Self> {
        Self::start_with_options(ctx, request, function_type, AccessClaimOptions::default()).await
    }

    pub(crate) async fn start_with_options<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
        options: AccessClaimOptions,
    ) -> wasmtime::Result<Self> {
        Self::start_with_options_and_authorize(ctx, request, function_type, options, async |_| {
            Ok(None)
        })
        .await
    }

    /// Resolves replay and scope readiness before authorizing a new immutable Start.
    pub(crate) async fn start_with_options_and_authorize<
        Ctx: WorkerCtx,
        E: DurableCallTrapError,
    >(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
        mut options: AccessClaimOptions,
        authorize: impl AsyncFnOnce(&mut DurableWorkerCtx<Ctx>) -> Result<Option<String>, E>,
    ) -> Result<Self, E> {
        let mut begun = Self::begin_inner(ctx, function_type, false)
            .await
            .map_err(|error| E::from_durable_call_trap(error.into()))?;
        let started_replaying = !begun.is_live();
        let _readiness_permit =
            started_replaying.then(|| LiveCallPermit::new(ctx.state.live_host_call_counter()));
        let parent_start_index = options
            .parent_start_index
            .or(ctx.entity_parent_start_index());
        begun.execution_scope.parent_start_index = parent_start_index;
        begun.retry = begun
            .retry
            .with_parent_start_index(parent_start_index)
            .with_incomplete_repair_authorized_by_scope(
                options.authorizes_incomplete_repair(ctx.entity_parent_start_index()),
            );
        match begun
            .resolve_with_recovery(ctx, &mut options.scope_replay_recovery)
            .await?
        {
            ResolvedCall::Live(begun) => {
                if !begun.retry.durable_execution_state().snapshotting_mode {
                    options
                        .scope_replay_recovery
                        .await_new_call_readiness::<Pair>()
                        .await?;
                }
                let denial = authorize(ctx).await?;
                let request: HostRequest = request.into();
                let mut session = begun
                    .start_live_with_host_request_index(ctx, denial, move |_| Ok((request, None)))
                    .await?;
                session.scope_replay_recovery = options.scope_replay_recovery.into();
                Ok(session)
            }
            ResolvedCall::Replay(mut session) => {
                session.scope_replay_recovery = options.scope_replay_recovery.into();
                Ok(session)
            }
        }
    }

    pub(crate) async fn start_with_agent_authority<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
    ) -> wasmtime::Result<Self> {
        Self::start_inner(ctx, request, function_type, true).await
    }

    pub(crate) async fn start_with_agent_authority_capture<Ctx: WorkerCtx, T>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
        mut capture: impl FnMut(&mut DurableWorkerCtx<Ctx>) -> T,
    ) -> wasmtime::Result<(Self, Option<T>)> {
        let (begun, mut captured) =
            Self::begin_with_agent_authority_capture(ctx, function_type, &mut capture).await?;
        let handle = match begun.resolve(ctx).await? {
            ResolvedCall::Live(begun) => {
                if captured.is_none() {
                    captured = Some(ctx.with_agent_authority_at_boundary(capture).await?);
                }
                begun.start_live(ctx, request).await?
            }
            ResolvedCall::Replay(handle) => handle,
        };
        Ok((handle, captured))
    }

    async fn start_inner<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        function_type: DurableFunctionType,
        requires_agent_authority: bool,
    ) -> wasmtime::Result<Self> {
        let begun = Self::begin_inner(ctx, function_type, requires_agent_authority).await?;
        let resolved = match begun.resolve(ctx).await {
            Ok(resolved) => resolved,
            Err(error) => return Err(with_actual_request(error, request.into()).into()),
        };
        match resolved {
            ResolvedCall::Live(begun) => Ok(begun.start_live(ctx, request).await?),
            ResolvedCall::Replay(handle) => Ok(handle),
        }
    }

    pub(crate) async fn start_prepared_context<T, D, Ctx, F>(
        store: &(impl DurableAccess<T, D> + ?Sized),
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        prepared: PreparedContextStart<Pair, P, Ctx>,
        build_request: F,
    ) -> anyhow::Result<Self>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
        F: AsyncFnOnce(AccessStartContext) -> Result<Pair::Req, WorkerExecutorError>,
    {
        process_pending_replay_events_access(store, get_ctx).await?;
        Self::continue_prepared_context(
            store,
            get_ctx,
            prepared,
            async |context, _| Ok(StartRequest::Ready(build_request(context).await?)),
            None,
            None,
            None::<fn(&mut DurableWorkerCtx<Ctx>)>,
        )
        .await
    }

    pub(super) async fn continue_prepared_context<T, D, Ctx, R, C, F, E>(
        store: &(impl DurableAccess<T, D> + ?Sized),
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        prepared: PreparedContextStart<Pair, P, Ctx>,
        build_request: F,
        build_span: Option<BuildSpanCallback>,
        span_observer: Option<Arc<dyn CallSpanObserver>>,
        capture: Option<C>,
    ) -> Result<Self, E>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
        C: FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
        R: Send + 'static,
        F: AsyncFnOnce(AccessStartContext, Option<R>) -> Result<StartRequest<Pair::Req>, E>,
        E: DurableCallTrapError,
    {
        let PreparedContextStart { prepared } = prepared;
        let host_internal_calls = prepared.claim_options.host_internal_calls;
        if let Err(err) = drain_dropped_call_events_context(store, get_ctx).await {
            return Err(E::from_durable_call_trap(err.into_marked_anyhow()));
        }

        let executed = Self::execute_access_start(
            store,
            get_ctx,
            prepared,
            build_request,
            build_span,
            span_observer,
            capture,
        )
        .await?;
        let mut session = store.with(|mut access| {
            let ctx = get_ctx(access.data_mut());
            Self::finish_access_start(ctx, executed)
        });
        session.host_internal_calls = host_internal_calls;
        Ok(session)
    }

    /// The initiation-time execution scope and retry controller of a call, captured before its
    /// first `await`. Shared by the accessor and the direct start paths.
    fn initiation_scope<Ctx: WorkerCtx>(
        ctx: &DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        durable_execution_state: DurableExecutionState,
        claim_options: &AccessClaimOptions,
        parent_start_index: Option<OplogIndex>,
        observational_owner: Option<OplogIndex>,
        invocation_id: Option<DurableInvocationId>,
    ) -> (BegunCallExecutionScope, InFunctionRetryController) {
        let execution_scope = BegunCallExecutionScope {
            entity_parent_start_index: ctx.entity_parent_start_index(),
            parent_start_index,
            observational_owner,
            invocation_id,
            logical_key_position: None,
            agent_invocation: ctx.state.get_current_idempotency_key(),
        };
        let retry =
            InFunctionRetryController::new(function_type, durable_execution_state, Pair::FQFN)
                .with_parent_start_index(parent_start_index)
                .with_incomplete_repair_authorized_by_scope(
                    claim_options.authorizes_incomplete_repair(ctx.entity_parent_start_index()),
                );
        (execution_scope, retry)
    }

    pub(super) fn prepare_access_start<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        claim_options: AccessClaimOptions,
        custom_invocation_scope: Option<CustomInvocationScope>,
        requires_agent_authority: bool,
        invocation_id: Option<DurableInvocationId>,
    ) -> Result<BegunCall<Pair, P, Ctx>, WorkerExecutorError> {
        ctx.state
            .check_never_live_admission(&function_type, &Pair::HOST_FUNCTION_NAME)?;
        ctx.state.refuse_on_bootstrap_cursor(format_args!(
            "the accessor call {}",
            Pair::HOST_FUNCTION_NAME
        ))?;
        let durable_execution_state = InFunctionRetryHost::durable_execution_state(ctx);
        if claim_options.require_recorded_start
            && (durable_execution_state.is_live || durable_execution_state.snapshotting_mode)
        {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                ctx.state.replay_state.last_replayed_index().next(),
                format!("recorded {} Start", Pair::HOST_FUNCTION_NAME),
                "historical call has no recorded Start",
            ));
        }
        DurabilityHost::observe_function_call(ctx, Pair::INTERFACE, Pair::FUNCTION);
        if !is_accessor_supported_function_type(&function_type) {
            return Err(WorkerExecutorError::runtime(format!(
                "p3 accessor durable call path supports only ReadLocal/WriteLocal/ReadRemote/WriteRemote, got {function_type:?}"
            )));
        }
        if is_write_side_effect_for_access(&function_type)
            && let Err(GolemSpecificWasmTrap::WorkerReadOnlyViolation {
                method,
                host_function,
            }) = DurableWorkerCtx::check_read_only_allows(ctx, Pair::FQFN)
        {
            return Err(WorkerExecutorError::ReadOnlyViolation {
                method,
                host_function,
            });
        }

        let parent_start_index = claim_options
            .parent_start_index
            .or(ctx.entity_parent_start_index());
        let parent_start_index = if let Some(owner) = &claim_options.host_internal_owner {
            if owner.execution_scope.entity_parent_start_index != ctx.entity_parent_start_index() {
                return Err(WorkerExecutorError::runtime(
                    "host-internal call belongs to a different entity Store",
                ));
            }
            Some(owner.start_index)
        } else {
            parent_start_index
        };
        let observational_owner = resolve_observational_owner(
            ctx,
            claim_options.observational_owner,
            custom_invocation_scope,
        )?;
        let is_live = durable_execution_state.is_live;
        let live_host_calls = ctx.state.live_host_call_counter();
        Ok(Self::new_begun(
            ctx,
            function_type,
            durable_execution_state,
            claim_options,
            parent_start_index,
            observational_owner,
            invocation_id,
            requires_agent_authority,
            is_live.then(|| LiveCallPermit::new(live_host_calls)),
        ))
    }

    /// The begun call of either start path, with its initiation-time scope captured from `ctx`.
    #[allow(clippy::too_many_arguments)]
    fn new_begun<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        durable_execution_state: DurableExecutionState,
        claim_options: AccessClaimOptions,
        parent_start_index: Option<OplogIndex>,
        observational_owner: Option<OplogIndex>,
        invocation_id: Option<DurableInvocationId>,
        requires_agent_authority: bool,
        live_call_permit: Option<LiveCallPermit>,
    ) -> BegunCall<Pair, P, Ctx> {
        let is_live = durable_execution_state.is_live;
        let unpersisted = durable_execution_state.snapshotting_mode;
        let (execution_scope, retry) = Self::initiation_scope(
            ctx,
            function_type,
            durable_execution_state,
            &claim_options,
            parent_start_index,
            observational_owner,
            invocation_id,
        );
        let cleanup_sink = ctx.state.dropped_call_event_sender();
        let live_host_calls = ctx.state.live_host_call_counter();
        BegunCall {
            is_live,
            unpersisted,
            requires_agent_authority,
            oplog: ctx.state.oplog.clone(),
            public_state: ctx.public_state.clone(),
            store_replay_state: ctx.state.store_replay_state.clone(),
            tool_entity: matches!(
                ctx.runtime,
                OwnerRuntime::Entity(AgentEntity::Tool(_) | AgentEntity::ToolMiddleware(_))
            ),
            tool_operation: ctx.entity_tool_operation(),
            admission_boundary: None,
            replay_state: ctx.state.replay_state.clone(),
            linear_memory: ctx.linear_memory.clone(),
            execution_scope,
            retry,
            drop_sink: P::production_drop_sink(ctx.state.dropped_call_event_sender()),
            cleanup_sink,
            claim_options,
            live_call_permit,
            live_host_calls,
            agent_auth_ctx: None,
            _phantom: PhantomData,
        }
    }

    pub(super) async fn execute_access_start<T, D, Ctx, R, C, F, E>(
        store: &(impl DurableAccess<T, D> + ?Sized),
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        prepared: BegunCall<Pair, P, Ctx>,
        build_request: F,
        build_span: Option<BuildSpanCallback>,
        span_observer: Option<Arc<dyn CallSpanObserver>>,
        capture: Option<C>,
    ) -> Result<ExecutedAccessStart<Pair, P>, E>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
        C: FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
        R: Send + 'static,
        F: AsyncFnOnce(AccessStartContext, Option<R>) -> Result<StartRequest<Pair::Req>, E>,
        E: From<WorkerExecutorError>,
    {
        let mut context = AccessorContext::new(store, get_ctx);
        let mut access = super::super::initiation::InlineInitiationAccess::new(&mut context);
        Self::execute_initiation_start(
            &mut access,
            prepared,
            build_request,
            build_span,
            span_observer,
            capture,
        )
        .await
    }

    pub(super) async fn execute_initiation_start<Ctx, R, C, F, E>(
        access: &mut impl super::super::initiation::InitiationAccess<Ctx>,
        mut prepared: BegunCall<Pair, P, Ctx>,
        build_request: F,
        build_span: Option<BuildSpanCallback>,
        span_observer: Option<Arc<dyn CallSpanObserver>>,
        capture: Option<C>,
    ) -> Result<ExecutedAccessStart<Pair, P>, E>
    where
        Ctx: WorkerCtx,
        C: FnMut(&mut DurableWorkerCtx<Ctx>) -> R + Send + 'static,
        R: Send + 'static,
        F: AsyncFnOnce(AccessStartContext, Option<R>) -> Result<StartRequest<Pair::Req>, E>,
        E: From<WorkerExecutorError>,
    {
        // Match borrowed admission: capture live authority before appending the Start.
        // A replaying call captures nothing until claim continuation goes live.
        let mut capture = capture.map(|mut capture| {
            move |ctx: &mut DurableWorkerCtx<Ctx>| {
                (DurableWorkerCtx::agent_auth_ctx(ctx), capture(ctx))
            }
        });
        let mut captured = if let Some(capture_fn) = capture.take() {
            let (returned_capture, captured) =
                crate::durable_host::call_coordinator::capture_live_agent_authority_initiation(
                    access, capture_fn,
                )
                .await?;
            capture = Some(returned_capture);
            captured
        } else {
            None
        };
        let synchronized_at_admission =
            capture.is_none() && prepared.is_live && !prepared.unpersisted;
        if synchronized_at_admission {
            let _boundary_guard =
                crate::durable_host::call_coordinator::lock_synchronized_card_event_boundary_initiation(access).await?;
        }
        let admission_hook = if prepared.is_live {
            None
        } else {
            access.window(|ctx| ctx.replay_admission_hook()).await?
        };
        if let Some(hook) = &admission_hook {
            hook.before_replay_access_start(Pair::FQFN, ReplayAdmissionStage::BeforeScope)
                .await;
        }
        if let Some(hook) = &admission_hook {
            hook.before_replay_access_start(Pair::FQFN, ReplayAdmissionStage::AfterScope)
                .await;
        }

        // Claim before building the request. Concurrent replay may have reached the shared live
        // tail while this Store was waiting to run; observing that transition in the claim's
        // cursor transaction lets an incomplete entity continuation build with live semantics.
        // Missing claims while the cursor remains replaying are still strict divergence.
        let replay = prepared
            .resolve_against_history_initiation(access, span_observer.clone())
            .await?;
        let live_call_permit = prepared.live_call_permit.take();
        let execution_scope = prepared.execution_scope;
        let retry = prepared.retry;
        let is_live = prepared.is_live;
        if replay.is_some()
            && let Some(hook) = &admission_hook
        {
            hook.before_replay_access_start(Pair::FQFN, ReplayAdmissionStage::AfterStart)
                .await;
        }

        if let Some(mut capture_fn) = capture.take()
            && captured.is_none()
            && is_live
        {
            captured = if prepared.unpersisted && access.window(|ctx| ctx.state.is_replay()).await?
            {
                // Snapshot loading uses reconstructed authority, not current card state.
                Some(access.window(move |ctx| capture_fn(ctx)).await?)
            } else {
                crate::durable_host::call_coordinator::capture_live_agent_authority_initiation(
                    access, capture_fn,
                )
                .await
                .map(|(_, captured)| captured)
                .and_then(|captured| {
                    captured.ok_or_else(|| {
                        WorkerExecutorError::runtime(
                            "authority-bearing call did not switch to live execution",
                        )
                    })
                })
                .map(Some)?
            };
        }
        let (agent_auth_ctx, captured) = match captured {
            Some((auth, captured)) => (
                prepared.requires_agent_authority.then_some(auth),
                Some(captured),
            ),
            None => (None, None),
        };

        if is_live && !prepared.unpersisted {
            prepared
                .claim_options
                .scope_replay_recovery
                .await_new_call_readiness::<Pair>()
                .await?;
        }

        if let Some(check) = prepared.claim_options.permission_check.take() {
            let decision = if is_live
                && !(prepared.unpersisted && access.window(|ctx| !ctx.state.is_live()).await?)
            {
                Some(match check.targets {
                    Ok(targets) => {
                        let describe_denial = check.describe_denial;
                        crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_initiation(access, &targets)
                            .await?
                            .map_err(|error| {
                                let denial = error.to_safe_string();
                                match describe_denial {
                                    Some(describe) => describe(denial),
                                    None => denial,
                                }
                            })
                    }
                    Err(denial) => Err(denial),
                })
            } else {
                None
            };
            prepared.claim_options.denial = decision
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .cloned();
            let _ = check.decision.send(decision);
        }

        // Build after permission admission and before Start, including on replay for positional
        // side entries. Snapshot loading retains its reconstructed authority behavior above.
        let request = build_request(
            AccessStartContext {
                is_live,
                is_denied: prepared.claim_options.denial.is_some(),
            },
            captured,
        )
        .await?;

        if is_live
            && !prepared.unpersisted
            && let Some(hook) = access.window(|ctx| ctx.replay_admission_hook()).await?
        {
            hook.before_replay_access_start(Pair::FQFN, ReplayAdmissionStage::BeforeLiveStart)
                .await;
        }

        if is_live {
            let live_call_permit = live_call_permit.ok_or_else(|| {
                WorkerExecutorError::runtime(format!(
                    "{} requires a live-call permit before execution",
                    Pair::FQFN
                ))
            })?;
            if prepared.unpersisted {
                let start_idx = prepared.oplog.current_oplog_index().await;
                Ok(ExecutedAccessStart {
                    start_idx,
                    state: SessionState::executing(CallRecording::Unrecorded, live_call_permit),
                    replay_drop: prepared.claim_options.replay_drop,
                    requires_agent_authority: prepared.requires_agent_authority,
                    agent_auth_ctx,
                    execution_scope: execution_scope.finish(start_idx),
                    retry,
                    scope_replay_recovery: prepared.claim_options.scope_replay_recovery,
                    drop_sink: prepared.drop_sink,
                    cleanup_sink: prepared.cleanup_sink,
                    _phantom: PhantomData,
                })
            } else {
                if !access.window(|ctx| ctx.state.is_live()).await? {
                    return Err(WorkerExecutorError::runtime(
                        "live accessor start returned to replay during boundary synchronization",
                    )
                    .into());
                }
                let function_type = retry.function_type().clone();
                let parent_start_index = execution_scope.parent_start_index;
                let observational_owner = execution_scope.observational_owner;
                let invocation_id = execution_scope.invocation_id;
                let denial = prepared.claim_options.denial.clone();
                let function_name = prepared.claim_options.function_name::<Pair>();
                let custom = prepared.claim_options.custom_function_name.is_some();
                let request_denied = denial.is_some();
                let span_activity = if span_observer.is_some() {
                    Some(
                        access
                            .window(|ctx| ctx.tail_work_tracker().activity())
                            .await?,
                    )
                } else {
                    None
                };
                let (owner, worker, inputs, adopted) = access
                    .window(move |ctx| {
                        (
                            ctx.state.owner_wallet.clone(),
                            ctx.public_state.worker().clone(),
                            ctx.authority_scope_inputs(),
                            // The authority this call synchronized at admission. The boundary check
                            // below accepts it only if nothing was published since; otherwise the
                            // owner synchronizes again.
                            synchronized_at_admission.then(|| {
                                (
                                    ctx.state.authority().synchronized_generation(),
                                    ctx.state.authority_wallet.clone(),
                                )
                            }),
                        )
                    })
                    .await?;
                let synchronize = {
                    let (owner, worker, inputs) = (owner.clone(), worker.clone(), inputs.clone());
                    move || {
                        let work = owner.synchronize(worker.clone(), inputs.clone(), false, true);
                        async move {
                            let observation = work
                                .await?
                                .expect("unrestricted synchronization returns a snapshot");
                            Ok::<_, WorkerExecutorError>((
                                observation.generation,
                                observation.wallet,
                            ))
                        }
                    }
                };
                let first_attempt = match adopted {
                    Some(adopted) => Ok(adopted),
                    None => Err(synchronize()),
                };
                let oplog = prepared.oplog.clone();
                let tasks = worker.tasks.clone();
                let (marker, teardown, initiation_context) = access
                    .window(|ctx| {
                        (
                            ctx.tool_trap_disposal.clone(),
                            TeardownProbe::new(
                                ctx.public_state.worker().shutdown_token(),
                                ctx.stream_runtime_teardown_probe(),
                            ),
                            ambient_trap_context(ctx),
                        )
                    })
                    .await?;
                let initiation_permit = Some(live_call_permit.clone());
                let initiation_scope = execution_scope.clone();
                let initiation_type = retry.function_type().clone();
                let sink = prepared.drop_sink.clone();
                let cleanup_sink = prepared.cleanup_sink.clone();
                let (send, receive) = tokio::sync::oneshot::channel();
                let (settled, settlement) = tokio::sync::oneshot::channel();
                // A span observer closes its own span.
                let close_start_span = span_observer.is_none();
                let initiation = tasks.spawn_metadata(async move {
                    let result = async {
                        let (mut generation, mut wallet) = match first_attempt {
                            Ok(adopted) => adopted,
                            Err(work) => work.await?,
                        };
                        let boundary = loop {
                            let boundary = owner.lock_boundary().await?;
                            if let Some(application) = owner.pending_replay_finalization() {
                                drop(boundary);
                                application.result.clone().await?;
                                (generation, wallet) = synchronize().await?;
                                continue;
                            }
                            if generation
                                == worker
                                    .published_authority_generation()
                                    .load(std::sync::atomic::Ordering::Acquire)
                                && Arc::ptr_eq(&wallet, &owner.snapshot())
                            {
                                break boundary;
                            }
                            drop(boundary);
                            (generation, wallet) = synchronize().await?;
                        };
                        let result = append_start(
                            &oplog,
                            StartHeader {
                                parent_start_index,
                                function_name,
                                invocation_id,
                                observational_owner,
                                durable_function_type: function_type,
                                denial,
                            },
                            move |start_index| match request {
                                StartRequest::Ready(request) => {
                                    let started = build_span
                                        .map(|builder| builder(start_index))
                                        .transpose()?;
                                    Ok((request.into(), started))
                                }
                                StartRequest::Indexed(build) => {
                                    let (request, started) = build(start_index, request_denied)?;
                                    Ok((request.into(), started))
                                }
                            },
                            move |start_index, entry| {
                                // All fallible preparation is complete. The actor pushes this
                                // entry without yielding; cleanup enqueued here follows the
                                // current job.
                                if let Some(observer) = span_observer {
                                    observer.started(start_index, entry, false);
                                }
                                drop(span_activity);
                            },
                        )
                        .await;
                        drop(boundary);
                        let result = result?;
                        if custom {
                            worker.commit_oplog_and_update_state(CommitLevel::Always).await?;
                        } else if initiation_type == DurableFunctionType::WriteRemote {
                            worker
                                .commit_oplog_and_update_state(CommitLevel::DurableOnly)
                                .await?;
                        }
                        Ok::<_, WorkerExecutorError>(result)
                    }
                    .await;
                    let result =
                        result.map(|(start_idx, request_upload)| AcceptedAccessStart::<P> {
                            call: Some(DroppedCall {
                                start_idx,
                                function_type: initiation_type,
                                request_upload: request_upload.clone(),
                                cancellation_recorder: None,
                                entity_admission: Pair::HOST_FUNCTION_NAME
                                    == golem_common::model::oplog::host_functions::GolemEntityInvoke::HOST_FUNCTION_NAME,
                                close_start_span,
                                span_finished: None,
                                span_observer: None,
                                trap_context: DurableCallTrapContext {
                                    retry_from: initiation_scope
                                        .finish(start_idx)
                                        .trap_retry_point(),
                                },
                                live_call_permit: initiation_permit,
                            }),
                            result: Some((start_idx, request_upload)),
                            marker,
                            sink,
                            cleanup_sink,
                            teardown,
                            _policy: PhantomData,
                        });
                    let completion = result.as_ref().map(|_| ()).map_err(Clone::clone);
                    let _ = send.send(result);
                    let _ = settled.send(completion);
                });
                drop(initiation.map_err(WorkerExecutorError::runtime)?);
                let mut cleanup = prepared.cleanup_sink.clone().map(|sink| {
                    AccessDropEventDrainGuard::new(
                        sink,
                        vec![DropEvent::AwaitCompletionMarker {
                            receipt: Some(MarkerReceipt::pending(settlement)),
                            trap_context: initiation_context,
                            live_call_permit: Some(live_call_permit.clone()),
                        }],
                    )
                });
                let accepted = receive
                    .await
                    .map_err(|_| WorkerExecutorError::Interrupted {
                        kind: InterruptKind::Jump,
                    })?;
                if let Some(cleanup) = &mut cleanup {
                    cleanup.disarm();
                }
                let (start_idx, state) = accepted?.into_executing(live_call_permit);
                Ok(ExecutedAccessStart {
                    start_idx,
                    state,
                    replay_drop: prepared.claim_options.replay_drop,
                    requires_agent_authority: prepared.requires_agent_authority,
                    agent_auth_ctx,
                    execution_scope: execution_scope.finish(start_idx),
                    retry,
                    scope_replay_recovery: prepared.claim_options.scope_replay_recovery,
                    drop_sink: prepared.drop_sink,
                    cleanup_sink: prepared.cleanup_sink,
                    _phantom: PhantomData,
                })
            }
        } else {
            let replay = replay.expect("a replaying accessor start must claim a recorded Start");
            let start_idx = replay.start_idx();
            Ok(ExecutedAccessStart {
                start_idx,
                state: SessionState::replaying(replay),
                replay_drop: prepared.claim_options.replay_drop,
                requires_agent_authority: prepared.requires_agent_authority,
                agent_auth_ctx,
                execution_scope: execution_scope.finish(start_idx),
                retry,
                scope_replay_recovery: prepared.claim_options.scope_replay_recovery,
                drop_sink: prepared.drop_sink,
                cleanup_sink: prepared.cleanup_sink,
                _phantom: PhantomData,
            })
        }
    }

    /// Builds the session of a call whose `Start` was appended or claimed. Both the accessor
    /// and the direct (Store-holding) start paths end here.
    pub(super) fn finish_access_start<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        executed: ExecutedAccessStart<Pair, P>,
    ) -> Self {
        if executed.state.has_recorded_start() {
            ctx.state.observe_bootstrap_start(executed.start_idx);
        }
        let mut session = DurableCallSession {
            start_idx: executed.start_idx,
            state: executed.state,
            cancellation_span_id: None,
            span_observer: None,
            cancellation_recorder: None,
            host_internal_calls: false,
            execution_scope: executed.execution_scope,
            retry: executed.retry,
            scope_replay_recovery: executed.scope_replay_recovery.into(),
            executor_shutdown: ctx.public_state.worker().shutdown_token(),
            runtime_teardown: ctx.stream_runtime_teardown_probe(),
            tool_trap_disposal: ctx.tool_trap_disposal.clone(),
            entity_admission: Pair::HOST_FUNCTION_NAME
                == golem_common::model::oplog::host_functions::GolemEntityInvoke::HOST_FUNCTION_NAME,
            requires_agent_authority: executed.requires_agent_authority,
            agent_auth_ctx: executed.agent_auth_ctx,
            drop_sink: executed.drop_sink,
            cleanup_sink: executed.cleanup_sink,
            _phantom: PhantomData,
        };
        if let Some(registration) = executed.replay_drop {
            registration.attach(ctx, &mut session);
        }
        session
    }

    /// First phase of a durable call: run `begin_durable_function` (read-only guard, pending replay
    /// events) and capture the retry state, *without* yet writing
    /// the host-call `Start` or claiming it on replay.
    ///
    /// This is the explicit two-phase entry point for the rare "two-step" calls whose request
    /// payload depends on the call's own `Start` index (e.g. an RPC scheduled invocation embeds
    /// an idempotency key derived from it). Such calls cannot use [`Self::start`] because the request
    /// is not yet known at admission. The common case stays on [`Self::start`], which is
    /// just `begin` + `resolve`, followed by `start_live` for a fresh call.
    pub(crate) async fn begin<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
    ) -> wasmtime::Result<BegunCall<Pair, P, Ctx>> {
        Self::begin_inner(ctx, function_type, false).await
    }

    pub(crate) async fn begin_with_agent_authority<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
    ) -> wasmtime::Result<BegunCall<Pair, P, Ctx>> {
        Self::begin_inner(ctx, function_type, true).await
    }

    pub(crate) async fn begin_with_agent_authority_capture<Ctx: WorkerCtx, T>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        capture: impl FnMut(&mut DurableWorkerCtx<Ctx>) -> T,
    ) -> wasmtime::Result<(BegunCall<Pair, P, Ctx>, Option<T>)> {
        let custom_invocation_scope =
            wasmtime::component::current_guest_task_context::<GuestTaskContext>()
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                .as_deref()
                .and_then(GuestTaskContext::current);
        let observational_owner = resolve_observational_owner(ctx, None, custom_invocation_scope)?;
        let invocation_id = ctx.direct_call_invocation_id()?;
        drain_queued_dropped_call_events(ctx).await?;
        DurabilityHost::observe_function_call(ctx, Pair::INTERFACE, Pair::FUNCTION);
        let captured = DurableCallCoordinator::new(ctx)
            .admit_with_agent_authority_capture(
                DurableCallAdmission::new(&function_type, Pair::FQFN)
                    .with_invocation_id(invocation_id),
                capture,
            )
            .await?;
        Ok((
            Self::finish_begin(
                ctx,
                function_type,
                false,
                None,
                observational_owner,
                invocation_id,
            ),
            captured,
        ))
    }

    async fn begin_inner<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        requires_agent_authority: bool,
    ) -> wasmtime::Result<BegunCall<Pair, P, Ctx>> {
        // Capture and validate the host task's immutable initiation-time context before the first
        // await. Calls already in flight retain this owner after the guest leaves the lexical scope.
        let custom_invocation_scope =
            wasmtime::component::current_guest_task_context::<GuestTaskContext>()
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                .as_deref()
                .and_then(GuestTaskContext::current);
        let observational_owner = resolve_observational_owner(ctx, None, custom_invocation_scope)?;
        // A direct call holds the Store, so it reserves its invocation id in guest call order.
        let invocation_id = ctx.direct_call_invocation_id()?;
        drain_queued_dropped_call_events(ctx).await?;
        DurabilityHost::observe_function_call(ctx, Pair::INTERFACE, Pair::FUNCTION);

        // Read-only guard, pending replay events and durable-scope recovery all happen inside the
        // durable-call coordinator.
        let admission =
            DurableCallAdmission::new(&function_type, Pair::FQFN).with_invocation_id(invocation_id);
        let agent_auth_ctx = if requires_agent_authority {
            DurableCallCoordinator::new(ctx)
                .admit_with_agent_authority(admission)
                .await?
        } else {
            DurableCallCoordinator::new(ctx).admit(admission).await?;
            None
        };
        Ok(Self::finish_begin(
            ctx,
            function_type,
            requires_agent_authority,
            agent_auth_ctx,
            observational_owner,
            invocation_id,
        ))
    }

    fn finish_begin<Ctx: WorkerCtx>(
        ctx: &mut DurableWorkerCtx<Ctx>,
        function_type: DurableFunctionType,
        requires_agent_authority: bool,
        agent_auth_ctx: Option<AuthCtx>,
        observational_owner: Option<OplogIndex>,
        invocation_id: Option<DurableInvocationId>,
    ) -> BegunCall<Pair, P, Ctx> {
        let durable_execution_state = InFunctionRetryHost::durable_execution_state(ctx);
        let parent_start_index = ctx.entity_parent_start_index();
        // A direct call takes its live call permit when it appends its `Start`.
        let mut begun = Self::new_begun(
            ctx,
            function_type,
            durable_execution_state,
            AccessClaimOptions::default(),
            parent_start_index,
            observational_owner,
            invocation_id,
            requires_agent_authority,
            None,
        );
        begun.agent_auth_ctx = agent_auth_ctx;
        begun.execution_scope.logical_key_position = ctx.state.take_logical_key_position();
        begun
    }
}

impl<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx> BegunCall<Pair, P, Ctx> {
    pub(super) fn is_live(&self) -> bool {
        self.is_live
    }

    /// The inputs of this call's idempotency key.
    pub(crate) fn idempotency_key_position(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> IdempotencyKeyPosition {
        ctx.idempotency_key_position(self.execution_scope.logical_key_position)
    }

    /// Second phase on the live path: upload the request and append the eager host-call `Start`
    /// (or, while snapshotting, persist nothing).
    pub(crate) async fn start_live(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
    ) -> Result<DurableCallSession<Pair, P>, WorkerExecutorError> {
        let request: HostRequest = request.into();
        self.start_live_with_host_request_index(ctx, None, move |_| Ok((request, None)))
            .await
    }

    /// Second phase on the live path for a request whose durable identity, such as a derived
    /// idempotency key, depends on the call's own `Start` index. `build` runs in the oplog's
    /// serialized writer step after the index is assigned.
    pub(crate) async fn start_live_at_index(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        build: impl FnOnce(OplogIndex) -> Result<Pair::Req, WorkerExecutorError> + Send + 'static,
    ) -> Result<DurableCallSession<Pair, P>, WorkerExecutorError>
    where
        Pair::Req: Send + 'static,
    {
        self.start_live_with_host_request_index(ctx, None, move |start_index| {
            build(start_index).map(|request| (request.into(), None))
        })
        .await
    }

    /// Records a call that the host denied before it ran: a `Start` that holds the denial and an
    /// `End` with the pair's denied response. The operation does not run. Recovery of the `Start`
    /// alone completes it with the same response (see [`HostPayloadPair::denied_response`]).
    pub(crate) async fn start_live_denied(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        denial: String,
    ) -> anyhow::Result<Pair::Resp>
    where
        Pair: DeniablePair,
        Pair::Req: Clone + Send + 'static,
    {
        Ok(self
            .start_live_denied_at_index(ctx, denial, move |_| Ok((request, None)))
            .await?
            .1)
    }

    /// [`Self::start_live_denied`] for a request built from the call's own `Start` index. When
    /// `build` returns a span, the `Start` records it and the `End` closes it as denied; the
    /// recorded span is returned.
    pub(crate) async fn start_live_denied_at_index(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        denial: String,
        build: impl FnOnce(
            OplogIndex,
        ) -> Result<
            (Pair::Req, Option<golem_common::model::oplog::SpanStarted>),
            WorkerExecutorError,
        > + Send
        + 'static,
    ) -> anyhow::Result<(
        OplogIndex,
        Pair::Resp,
        Option<golem_common::model::oplog::SpanStarted>,
    )>
    where
        Pair: DeniablePair,
        Pair::Req: Clone + Send + 'static,
    {
        let built = Arc::new(std::sync::Mutex::new(None));
        let slot = built.clone();
        let handle = self
            .start_live_with_host_request_index(ctx, Some(denial.clone()), move |start_index| {
                let (request, span) = build(start_index)?;
                *slot.lock().unwrap() = Some((request.clone(), span.clone()));
                Ok((request.into(), span))
            })
            .await?;
        let (request, span) = built
            .lock()
            .unwrap()
            .take()
            .expect("an appended Start built its request");
        let start_index = handle.start_index();
        let response = Pair::denied(&request, &denial);
        let response = match &span {
            Some(started) => {
                handle
                    .complete_with_span(
                        ctx,
                        response,
                        golem_common::model::oplog::SpanFinished {
                            span_id: started.span_id.clone(),
                            finished_at: Timestamp::now_utc(),
                            outcome: golem_common::model::oplog::SpanOutcome::Denied,
                        },
                    )
                    .await?
            }
            None => handle.complete(ctx, response).await?,
        };
        Ok((start_index, response, span))
    }

    pub(crate) async fn start_live_with_span(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        request: Pair::Req,
        span_started: golem_common::model::oplog::SpanStarted,
    ) -> Result<DurableCallSession<Pair, P>, WorkerExecutorError> {
        let request: HostRequest = request.into();
        self.start_live_with_host_request_index(ctx, None, move |_| {
            Ok((request, Some(span_started)))
        })
        .await
    }

    async fn start_live_with_host_request_index(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        denial: Option<String>,
        build_request: impl FnOnce(
            OplogIndex,
        ) -> Result<
            (HostRequest, Option<golem_common::model::oplog::SpanStarted>),
            WorkerExecutorError,
        > + Send
        + 'static,
    ) -> Result<DurableCallSession<Pair, P>, WorkerExecutorError> {
        debug_assert!(self.is_live(), "start_live() called on a replay handle");
        let snapshotting = self.retry.durable_execution_state().snapshotting_mode;
        // The parent is captured explicitly at initiation, never from temporally-open siblings.
        let parent_start_index = self.execution_scope.parent_start_index;
        let (start_idx, recording) = if snapshotting {
            // Snapshotting persists no durable call records, but the request builder still runs so
            // callers can derive the same in-memory identity shape as a persisted call.
            let oplog = ctx.state.oplog.clone();
            let start_idx = oplog.current_oplog_index().await;
            let _ = build_request(start_idx)?;
            (start_idx, CallRecording::Unrecorded)
        } else {
            let (idx, request_upload) = append_start(
                &ctx.state.oplog,
                StartHeader {
                    parent_start_index,
                    function_name: Pair::HOST_FUNCTION_NAME,
                    invocation_id: self.execution_scope.invocation_id,
                    observational_owner: self.execution_scope.observational_owner,
                    durable_function_type: self.retry.function_type().clone(),
                    denial,
                },
                build_request,
                |_, _| {},
            )
            .await?;
            if self.retry.function_type() == &DurableFunctionType::WriteRemote {
                ctx.public_state
                    .worker()
                    .commit_oplog_and_update_state(CommitLevel::DurableOnly)
                    .await?;
            }
            (idx, CallRecording::Recorded { request_upload })
        };
        let permit = LiveCallPermit::new(ctx.state.live_host_call_counter());
        Ok(DurableCallSession::finish_access_start(
            ctx,
            ExecutedAccessStart {
                start_idx,
                state: SessionState::executing(recording, permit),
                replay_drop: self.claim_options.replay_drop,
                requires_agent_authority: self.requires_agent_authority,
                agent_auth_ctx: self.agent_auth_ctx,
                execution_scope: self.execution_scope.finish(start_idx),
                retry: self.retry,
                scope_replay_recovery: ScopeReplayRecovery::default(),
                drop_sink: self.drop_sink,
                cleanup_sink: self.cleanup_sink,
                _phantom: PhantomData,
            },
        ))
    }

    /// Claims recorded admission or publishes live continuation before live-only preparation.
    pub(crate) async fn resolve(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
    ) -> Result<ResolvedCall<Pair, P, Ctx>, WorkerExecutorError> {
        self.resolve_with_recovery(ctx, &mut ScopeReplayRecovery::Default)
            .await
    }

    async fn resolve_with_recovery(
        mut self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        recovery: &mut ScopeReplayRecovery,
    ) -> Result<ResolvedCall<Pair, P, Ctx>, WorkerExecutorError> {
        if self.is_live {
            return Ok(ResolvedCall::Live(self));
        }
        self.claim_options.scope_replay_recovery = std::mem::take(recovery);
        let resolved = self.resolve_against_history(ctx, None).await;
        *recovery = std::mem::take(&mut self.claim_options.scope_replay_recovery);
        match resolved? {
            Some(handle) => Ok(ResolvedCall::Replay(self.finish_replay(ctx, handle))),
            None => {
                // A direct call takes its live call permit when it appends its `Start`.
                self.live_call_permit = None;
                if self.requires_agent_authority {
                    self.agent_auth_ctx = ctx.capture_agent_auth_ctx_at_boundary().await?;
                    if self.agent_auth_ctx.is_none() {
                        return Err(WorkerExecutorError::runtime(
                            "replay-tail authority-bearing call did not switch to live execution",
                        ));
                    }
                }
                Ok(ResolvedCall::Live(self))
            }
        }
    }

    fn finish_replay(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        replay: ReplayCallHandle,
    ) -> DurableCallSession<Pair, P> {
        let start_idx = replay.start_idx();
        DurableCallSession::finish_access_start(
            ctx,
            ExecutedAccessStart {
                start_idx,
                state: SessionState::replaying(replay),
                replay_drop: self.claim_options.replay_drop,
                requires_agent_authority: self.requires_agent_authority,
                agent_auth_ctx: self.agent_auth_ctx,
                execution_scope: self.execution_scope.finish(start_idx),
                retry: self.retry,
                scope_replay_recovery: ScopeReplayRecovery::default(),
                drop_sink: self.drop_sink,
                cleanup_sink: self.cleanup_sink,
                _phantom: PhantomData,
            },
        )
    }
}

/// The fields of a host-call `Start` that its call captured at initiation.
pub(super) struct StartHeader {
    pub(super) parent_start_index: Option<OplogIndex>,
    pub(super) function_name: HostFunctionName,
    pub(super) invocation_id: Option<DurableInvocationId>,
    pub(super) observational_owner: Option<OplogIndex>,
    pub(super) durable_function_type: DurableFunctionType,
    pub(super) denial: Option<String>,
}

/// Appends a call's host-call `Start` in one serialized writer step. `build` runs after the
/// `Start` index is assigned and returns the request and the span the `Start` records;
/// `on_appended` sees the entry before the writer pushes it. A big request blob's upload is
/// begun but not awaited, so concurrent calls' `Start`s stay in initiation order; the returned
/// upload is awaited before the call's terminal.
pub(super) async fn append_start(
    oplog: &Arc<dyn Oplog>,
    header: StartHeader,
    build: impl FnOnce(
        OplogIndex,
    ) -> Result<
        (HostRequest, Option<golem_common::model::oplog::SpanStarted>),
        WorkerExecutorError,
    > + Send
    + 'static,
    on_appended: impl FnOnce(OplogIndex, &OplogEntry) + Send + 'static,
) -> Result<(OplogIndex, PendingUpload), WorkerExecutorError> {
    let built = Arc::new(std::sync::Mutex::new((OplogIndex::INITIAL, None)));
    let span = built.clone();
    oplog
        .add_start_with_indexed_reserved_payload(
            move |start_index| {
                let (request, span_started) =
                    build(start_index).map_err(|error| error.to_string())?;
                *built.lock().unwrap() = (start_index, span_started.map(Box::new));
                Ok(request)
            },
            move |request_payload| {
                let (start_index, span_started) = {
                    let mut built = span.lock().unwrap();
                    (built.0, built.1.take())
                };
                let entry = OplogEntry::Start {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: header.parent_start_index,
                    function_name: header.function_name,
                    invocation_id: header.invocation_id,
                    observational_owner: header.observational_owner,
                    request: Some(request_payload),
                    durable_function_type: header.durable_function_type,
                    span_started,
                    denial: header.denial,
                };
                on_appended(start_index, &entry);
                entry
            },
        )
        .await
        .map_err(start_write_error)
}

/// A durable call's `Start` that could not be written: a refusal keeps its type, so the call traps
/// as the lost shard it is; anything else is the payload that could not be built.
fn start_write_error(err: crate::services::oplog::OplogError) -> WorkerExecutorError {
    match err {
        fence @ crate::services::oplog::OplogError::Fenced(_) => fence.into(),
        err => WorkerExecutorError::runtime(format!(
            "failed to serialize and store durable call request: {err}"
        )),
    }
}

/// `error` with `request` as the request of the call that the replay made, when `error` is a
/// replay divergence whose actual step is a host call without a request. The direct path builds
/// its request before it claims the recorded `Start`.
fn with_actual_request(error: WorkerExecutorError, request: HostRequest) -> WorkerExecutorError {
    match error {
        WorkerExecutorError::UnexpectedOplogEntry { mut divergence } => {
            if let ReplayStep::HostCall(call) = &mut divergence.actual
                && call.request.is_none()
                && call.carries_request
            {
                call.request = host_request_to_public_value(request).ok().map(Box::new);
            }
            WorkerExecutorError::UnexpectedOplogEntry { divergence }
        }
        error => error,
    }
}

#[cfg(test)]
#[test_r::test]
fn actual_replay_request_redacts_substitution_metadata() {
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::payload::types::{
        SecretSubstitution, SecretSubstitutionLocation, SerializableWebsocketReconstructionPolicy,
    };
    use golem_common::model::oplog::{
        HostRequestWebsocketConnect, ReplayDivergence, ReplayHostCall,
    };
    use golem_common::schema::SchemaValue;
    use golem_common::schema::schema_value::SecretOwner;

    let request = HostRequestWebsocketConnect {
        url: "wss://example.com/socket".into(),
        headers: None,
        reconstruction_policy: SerializableWebsocketReconstructionPolicy::ReportConnectionLoss,
        substitutions: vec![SecretSubstitution {
            environment_id: EnvironmentId::new(),
            owner: SecretOwner::Tool {
                tool_name: "not-public".into(),
            },
            secret_id: uuid::Uuid::from_u128(90),
            path: vec!["github".into(), "u1".into()],
            revision: 7_u64.try_into().unwrap(),
            location: SecretSubstitutionLocation::Header("authorization".into()),
            auth: None,
            deployment_revision: Some(12_u64.try_into().unwrap()),
        }],
    };
    let error = WorkerExecutorError::UnexpectedOplogEntry {
        divergence: Box::new(ReplayDivergence {
            oplog_index: OplogIndex::INITIAL,
            expected: ReplayStep::described("other call"),
            actual: ReplayStep::HostCall(ReplayHostCall {
                function_name: HostFunctionName::WebsocketClientConnect.to_string(),
                durable_function_type: DurableFunctionType::WriteRemote.into(),
                parent_start_index: None,
                invocation_id: None,
                observational_owner: None,
                carries_request: true,
                request: None,
            }),
            mismatched: Vec::new(),
            replay_start: None,
        }),
    };
    let WorkerExecutorError::UnexpectedOplogEntry { divergence } =
        with_actual_request(error, request.into())
    else {
        panic!("expected a replay divergence")
    };
    let ReplayStep::HostCall(call) = divergence.actual else {
        panic!("expected actual host call")
    };
    let actual = call.request.unwrap();
    assert!(
        matches!(actual.value(), SchemaValue::Record { fields } if fields.len() == 4
        && fields[0] == SchemaValue::String("wss://example.com/socket".into())
        && fields[3] == SchemaValue::List { elements: vec![SchemaValue::String("‹secret github.u1 r7›".into())] })
    );
    assert!(!format!("{:?}", actual.graph()).contains("SecretSubstitution"));
}

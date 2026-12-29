use super::*;

impl PendingFilesystemLimitUpdate {
    pub(super) fn push(
        &mut self,
        allocated_bytes: u64,
        sender: Sender<Result<(), WorkerExecutorError>>,
    ) {
        self.allocated_bytes = allocated_bytes;
        self.senders.push(sender);
    }

    pub(super) fn complete(self, result: Result<(), WorkerExecutorError>) {
        for sender in self.senders {
            let _ = sender.send(result.clone());
        }
    }
}

pub(super) fn coalesce_filesystem_limit_update(
    allocated_bytes: u64,
    sender: Sender<Result<(), WorkerExecutorError>>,
    receiver: &mut UnboundedReceiver<WorkerCommand>,
    deferred_wakeups: &mut VecDeque<WorkerCommand>,
) -> PendingFilesystemLimitUpdate {
    let mut update = PendingFilesystemLimitUpdate {
        allocated_bytes,
        senders: vec![sender],
    };
    let pending_wakeups = std::mem::take(deferred_wakeups);
    let mut absorb = |command| match command {
        WorkerCommand::UpdateFilesystemLimit {
            allocated_bytes,
            sender,
        } => update.push(allocated_bytes, sender),
        command => deferred_wakeups.push_back(command),
    };
    for command in pending_wakeups {
        absorb(command);
    }
    while let Ok(command) = receiver.try_recv() {
        absorb(command);
    }
    update
}

pub(super) fn coalesce_delayed_retry_prefix<Ctx: WorkerCtx>(
    receiver: &mut UnboundedReceiver<WorkerCommand>,
    deferred_wakeups: &mut VecDeque<WorkerCommand>,
    prefix_len: usize,
) -> DelayedRetryCommands {
    let mut commands = DelayedRetryCommands::default();
    let mut work_available = false;

    for _ in 0..prefix_len {
        let Ok(command) = receiver.try_recv() else {
            break;
        };
        match command {
            WorkerCommand::WorkAvailable => work_available = true,
            WorkerCommand::InternalStatusChanged => {}
            WorkerCommand::UpdateFilesystemLimit { sender, .. } => {
                commands.filesystem_limit_updates.push(sender);
            }
        }
    }

    if work_available {
        InvocationLoop::<Ctx>::defer_wakeup(deferred_wakeups, WorkerCommand::WorkAvailable);
    }

    commands
}

pub(super) fn apply_delayed_retry_commands_after_unload(commands: DelayedRetryCommands) {
    for sender in commands.filesystem_limit_updates {
        let _ = sender.send(Ok(()));
    }
}

impl<Ctx: WorkerCtx> InvocationLoop<Ctx> {
    pub(super) fn defer_wakeup(
        deferred_wakeups: &mut VecDeque<WorkerCommand>,
        command: WorkerCommand,
    ) {
        let already_deferred = match &command {
            WorkerCommand::WorkAvailable => deferred_wakeups
                .iter()
                .any(|command| matches!(command, WorkerCommand::WorkAvailable)),
            WorkerCommand::InternalStatusChanged => true,
            WorkerCommand::UpdateFilesystemLimit { .. } => false,
        };

        if !already_deferred {
            deferred_wakeups.push_back(command);
        }
    }

    /// Whether an invocation of `pending` is due, for which the loop then wakes itself. The command
    /// that came with the invocation does not wake it when the busy period took it from the queue
    /// before the invocation could start. A settlement whose commit waits for the next start also
    /// needs the wakeup.
    pub(super) fn yields_to_due_work(
        deferred_wakeups: &mut VecDeque<WorkerCommand>,
        pending: &[PendingInvocationRef],
        now: Timestamp,
    ) -> bool {
        let is_due = pending.iter().any(|pending| pending.is_due(now));
        if is_due {
            Self::defer_wakeup(deferred_wakeups, WorkerCommand::WorkAvailable);
        }
        is_due
    }
}

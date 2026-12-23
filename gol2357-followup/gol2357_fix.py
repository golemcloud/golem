"""usage: gol2357_fix.py <root> tests|fix"""
import sys
root, phase = sys.argv[1:]
H = root + "/golem-worker-executor/src/durable_host/p3/http/"
def edit(path, pairs):
    s = open(path).read()
    for old, new in pairs:
        assert s.count(old) == 1, (path, s.count(old), old)
        s = s.replace(old, new)
    open(path, "w").write(s)
main = "fn prepare_for_status_retry" in open(H + "request_body.rs").read()
prep = "prepare_for_status_retry" if main else "prepare_for_retry"
if phase == "tests":
    anchor = '''    #[test]
    #[timeout("10s")]
    async fn transmission_settles_late_accepted_frame_upload_failure() {
'''
    edit(H + "request_body.rs", [(anchor, '''    #[test]
    #[timeout("10s")]
    async fn recordings_settle_only_after_the_body_state_is_updated() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let oplog = FrameTestOplog::gated();
        let durable = DurableRequestBody::new(
            frame_body(vec![Frame::data(Bytes::from_static(b"upload"))], None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        assert!(durable.replayer().frame().await.unwrap().is_ok());

        let (locked_tx, locked_rx) = oneshot::channel();
        let released = Arc::new(AtomicBool::new(false));
        let holder = std::thread::spawn({
            let durable = durable.clone();
            let released = released.clone();
            move || {
                let _state = durable.lock_state();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                released.store(true, Ordering::SeqCst);
            }
        });
        locked_rx.await.unwrap();
        oplog.release_uploads(1);
        durable.recovery.settle_recordings().await;

        assert!(
            released.load(Ordering::SeqCst),
            "settlement must not finish while the body state update is delayed"
        );
        assert!(!durable.has_pending_recordings());
        holder.join().unwrap();
    }

''' + anchor)])
    t = root + "/golem-worker-executor-tests/tests/in_function_retry/p3.rs"
    if "http_resuming_response_body_after_content_length_upload" not in open(t).read():
        anchor = "#[test]\n#[tracing::instrument]\nasync fn http_resuming_response_body_inline_retry_on_body_read_failure("
        edit(t, [(anchor, '''#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn http_resuming_response_body_after_content_length_upload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, InlineRetry::FAST.overrides()).await?;
    let (port, connections, ranges) =
        start_partial_response_http_server(1, 4, 8, 200, 200, true).await;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient4");
    executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), port.to_string())]),
            Vec::new(),
        )
        .await?;

    // The transport stops reading at the declared length, before the body ends.
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "p3_terminal_post", data_value!())
        .await?
        .into_typed::<String>()?;

    assert_eq!(result, "200 \\0\\u{1}\\u{2}\\u{3}\\u{4}\\u{5}\\u{6}\\u{7}");
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(ranges.load(Ordering::SeqCst), 1);
    Ok(())
}

''' + anchor)])
else:
    edit(H + "request_body.rs", [
('''            {
                let mut producer = recovery.producer.lock().unwrap();
                producer.pending -= 1;
                if let Err(error) = &result
                    && (producer.error.is_none() || matches!(error, OplogError::Fenced(_)))
                {
                    producer.error = Some(error.clone());
                }
                for waker in producer.wakers.drain(..) {
                    waker.wake();
                }
            }
            let mut state = shared
                .lock()
                .expect("p3 durable request body mutex poisoned");
            state.pending_recordings -= 1;
''', '''            // Hold the state lock while the recovery is updated, so neither a settled
            // recording nor its failure is visible in only one of them.
            let mut state = shared
                .lock()
                .expect("p3 durable request body mutex poisoned");
            state.pending_recordings -= 1;
            let mut producer = recovery.producer.lock().unwrap();
            producer.pending -= 1;
            if let Err(error) = &result
                && (producer.error.is_none() || matches!(error, OplogError::Fenced(_)))
            {
                producer.error = Some(error.clone());
            }
            for waker in producer.wakers.drain(..) {
                waker.wake();
            }
            drop(producer);
'''),
('''    /// Whether any data or trailers frames were already pulled from the live
    /// guest body''', '''    /// Whether a resend can send its whole body without the guest writer: the
    /// body ended, or every byte that the transport sends was already pulled.
    /// `None` means that the transport reads until the body ends.
    pub(super) fn covers_transport_body(&self, length: Option<u64>) -> bool {
        let state = self.lock_state();
        matches!(state.terminal, Some(RequestBodyTerminal::End))
            || length == Some(state.next_offset)
    }

    /// Whether any data or trailers frames were already pulled from the live
    /// guest body'''),
('''    #[test]
    #[timeout("10s")]
    async fn recordings_settle_only_after_the_body_state_is_updated() {
''', '''    #[test]
    #[timeout("10s")]
    async fn open_body_covers_only_an_already_pulled_transport_length() {
        use futures::StreamExt as _;
        let open_body = |frames: Vec<Result<Frame<Bytes>, ErrorCode>>| {
            DurableRequestBody::new(
                http_body_util::StreamBody::new(
                    futures::stream::iter(frames).chain(futures::stream::pending()),
                )
                .boxed_unsync(),
                FrameTestOplog::new(),
                OplogIndex::INITIAL,
                true,
                Default::default(),
            )
        };

        let empty = open_body(Vec::new());
        assert!(futures::poll!(empty.replayer().frame()).is_pending());
        assert!(empty.covers_transport_body(Some(0)));
        assert!(!empty.covers_transport_body(None));

        let prefix = open_body(vec![Ok(Frame::data(Bytes::from_static(b"hello")))]);
        assert!(prefix.replayer().frame().await.unwrap().is_ok());
        assert!(prefix.covers_transport_body(Some(5)));
        assert!(!prefix.covers_transport_body(Some(6)));
        assert!(!prefix.covers_transport_body(None));
    }

    #[test]
    #[timeout("10s")]
    async fn recordings_settle_only_after_the_body_state_is_updated() {
'''),
])
    edit(H + "rebuild.rs", [
("requires a fresh or completely recorded body;", "must not need the guest writer;"),
('''        // Only resend a fresh or completely recorded body in the same session.
''', '''        // Only resend a body that the transport can send without that writer.
'''),
('''        if !durable_body.can_replay_after_send_failure() {
            return ResendOutcome::Refused(
                "the request body is still open or incomplete".to_string(),
            );
        }
        if !replayable {
            return ResendOutcome::Refused(
                "the request body could not be replayed (guest body error or a \\
                     frame-recording failure)"
                    .to_string(),
            );
        }
''', '''        if !replayable {
            return ResendOutcome::Refused(
                "the request body could not be replayed (guest body error or a \\
                     frame-recording failure)"
                    .to_string(),
            );
        }
        if !durable_body.covers_transport_body(transport_body_length(&rebuild.request)) {
            return ResendOutcome::Refused("the request body is still open".to_string());
        }
'''),
('''#[cfg(test)]
mod tests {
''', '''/// The number of request-body bytes that the HTTP/1 transport sends, or `None` if it
/// reads until the body ends. It sends no body for GET, HEAD and CONNECT without a
/// declared length.
fn transport_body_length(request: &SerializableP3HttpClientSend) -> Option<u64> {
    match request
        .headers
        .get("content-length")
        .and_then(|values| values.first())
    {
        Some(length) => std::str::from_utf8(length).ok()?.trim().parse().ok(),
        None => matches!(
            request.method,
            SerializableHttpMethod::Get
                | SerializableHttpMethod::Head
                | SerializableHttpMethod::Connect
        )
        .then_some(0),
    }
}

#[cfg(test)]
mod tests {
'''),
])
    docs = "requires a complete request-body recording. If the upload is still open,"
    new = "resends only a body that no longer needs the guest writer: the body ended, or every byte that the transport sends (the declared `Content-Length`, or none for a GET, HEAD or CONNECT without one) was already pulled. If the upload is still open,"
    edit(root + "/.agents/skills/understanding-durable-execution/reference/retries.md", [(docs, new)])
    edit(root + "/golem-worker-executor/worker-executor-walkthrough.html", [(docs, new.replace("`Content-Length`", "<code>Content-Length</code>"))])
    # The transmission result gap (GOL-2367) stays, so the docs must not claim otherwise.
    for f in ("/.agents/skills/understanding-durable-execution/reference/retries.md", "/golem-worker-executor/worker-executor-walkthrough.html"):
        edit(root + f, [("The transmission future still belongs to the original send; response recovery must not report success for a different upload.", "The transmission future still belongs to the original send.")])

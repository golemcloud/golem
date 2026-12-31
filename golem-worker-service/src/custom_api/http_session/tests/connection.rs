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

//! Sessions of a client connection: the loss of the connection never cancels the invocation.

use super::*;
use test_r::test;

const SECOND_INPUT: u64 = 2;

pub fn connect_with(h: &Harness, start: InvocationStart, limits: HttpSessionLimits) -> HttpSession {
    HttpSession::run(
        SessionOwner::Connection,
        proto_agent(),
        start,
        h.transport.clone(),
        limits,
    )
    .unwrap()
}

fn connect(h: &Harness, start: InvocationStart) -> HttpSession {
    connect_with(h, start, limits())
}

fn item(value: u32) -> SchemaValue {
    SchemaValue {
        value: Some(schema_value::Value::U8Value(value)),
    }
}

async fn request(tail: &mut InvocationRequestStream) -> invocation_request::Request {
    input(
        timeout(Duration::from_secs(1), tail.next())
            .await
            .unwrap()
            .unwrap(),
    )
}

/// The stream, sequence and value of an input item.
pub async fn sent_item(tail: &mut InvocationRequestStream) -> (u64, u64, SchemaValue) {
    let invocation_request::Request::InputItem(item) = request(tail).await else {
        panic!("expected an input item")
    };
    let Some(input_stream_item::Payload::Value(value)) = item.payload else {
        panic!("expected a value")
    };
    (item.transport_stream_id, item.sequence, value)
}

/// The stream, sequence and terminal of an input end.
pub async fn sent_end(tail: &mut InvocationRequestStream) -> (u64, u64, StreamTerminal) {
    let invocation_request::Request::StreamEnd(end) = request(tail).await else {
        panic!("expected a stream end")
    };
    assert_eq!(end.direction(), StreamDirection::Input);
    (
        end.transport_stream_id,
        end.producer_sequence,
        end.outcome.unwrap().try_into().unwrap(),
    )
}

/// The epoch of a request that cancels the output of `stream_result`.
async fn cancelled_output_epoch(tail: &mut InvocationRequestStream) -> u64 {
    let invocation_request::Request::StreamEnd(end) = request(tail).await else {
        panic!("expected a stream end")
    };
    assert_eq!(end.direction(), StreamDirection::Output);
    assert_eq!(end.transport_stream_id, 9);
    assert_eq!(
        StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
        StreamTerminal::ConsumerCancelled { details: None }
    );
    end.epoch
}

async fn assert_detached(h: &mut Harness, tail: &mut InvocationRequestStream) {
    assert!(
        timeout(Duration::from_secs(1), tail.next())
            .await
            .unwrap()
            .is_none(),
        "the session sends nothing more and closes its request stream"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        h.cleanups.try_recv().is_err(),
        "the invocation is not cancelled"
    );
}

pub fn edit_accepted(
    mut response: InvocationResponse,
    edit: impl FnOnce(&mut InvocationAccepted),
) -> InvocationResponse {
    let Some(invocation_response::Response::Accepted(accepted)) = response.response.as_mut() else {
        unreachable!()
    };
    edit(accepted);
    response
}

pub fn queued(accepted: InvocationResponse) -> InvocationResponse {
    edit_accepted(accepted, |accepted| {
        accepted.component_revision = None;
        accepted.stream_mappings.clear();
    })
}

fn ready(accepted: InvocationResponse) -> InvocationResponse {
    let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
        unreachable!()
    };
    response(invocation_response::Response::Ready(accepted))
}

#[test]
#[test_timeout("10s")]
async fn a_lost_connection_delivers_its_items_then_ends_its_streams_and_detaches() {
    let mut h = harness(1);
    let mut session = connect(&h, start());
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));
    send(&h.response_txs[0], stream_result()).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Result(_)
    ));
    session
        .input
        .send_item(INPUT_STREAM_ID, item(7))
        .await
        .unwrap();
    drop(session);

    assert_eq!(sent_item(&mut tail).await, (INPUT_STREAM_ID, 0, item(7)));
    assert_eq!(cancelled_output_epoch(&mut tail).await, 1);
    // Output that nobody receives does not hold back the end of the input.
    for sequence in 0..4 {
        send(&h.response_txs[0], output_bytes(sequence, b"late", 1)).await;
    }
    send(&h.response_txs[0], ack(0, 1)).await;
    let (stream, sequence, terminal) = sent_end(&mut tail).await;
    assert_eq!((stream, sequence), (INPUT_STREAM_ID, 1));
    assert!(matches!(
        terminal,
        StreamTerminal::Failed(StreamError::Interrupted(_))
    ));
    send(&h.response_txs[0], ack(1, 1)).await;
    assert!(
        timeout(Duration::from_millis(50), tail.next())
            .await
            .is_err(),
        "the session waits for the end of the output"
    );
    send(&h.response_txs[0], producer_cancel(4)).await;
    assert_detached(&mut h, &mut tail).await;
}

#[test]
#[test_timeout("10s")]
async fn an_output_returned_after_the_connection_went_is_cancelled_on_each_attachment() {
    let mut h = harness(2);
    let mut session = connect(&h, start());
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    session
        .input
        .send_item(INPUT_STREAM_ID, item(7))
        .await
        .unwrap();
    drop(session);
    // The item is not acknowledged, so the session is still attached.
    assert_eq!(sent_item(&mut tail).await, (INPUT_STREAM_ID, 0, item(7)));
    send(&h.response_txs[0], stream_result()).await;
    assert_eq!(cancelled_output_epoch(&mut tail).await, 1);

    drop(h.response_txs.remove(0));
    let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    let resumed = edit_accepted(resumed_accepted(&resume, Some(0)), |accepted| {
        accepted.stream_mappings.push(output_mapping());
    });
    send(&h.response_txs[0], resumed).await;
    assert_eq!(cancelled_output_epoch(&mut tail).await, 2);
}

#[test]
#[test_timeout("10s")]
async fn a_finished_input_stays_finished_when_the_connection_goes() {
    let mut h = harness(1);
    let mut session = connect(&h, start());
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    session.input.finish_stream(INPUT_STREAM_ID).await.unwrap();
    drop(session);

    let (_, sequence, terminal) = sent_end(&mut tail).await;
    assert_eq!(sequence, 0);
    assert!(matches!(terminal, StreamTerminal::Finished));
    send(&h.response_txs[0], ack(0, 1)).await;
    assert_detached(&mut h, &mut tail).await;
}

#[test]
#[test_timeout("10s")]
async fn a_resume_replays_only_the_unacknowledged_items_of_each_input() {
    let two_inputs = |accepted: &mut InvocationAccepted| {
        let mut second = mapping(None);
        second.transport_stream_id = SECOND_INPUT;
        second.handle.as_mut().unwrap().stream_id = Some(uuid(102));
        accepted.stream_mappings.push(second);
    };
    let mut two_input_start = start();
    two_input_start.input = Some(SchemaValue {
        value: Some(schema_value::Value::ListValue(ListValue {
            elements: vec![stream_value(INPUT_STREAM_ID), stream_value(SECOND_INPUT)],
        })),
    });
    let mut h = harness(2);
    let mut session = connect(&h, two_input_start);
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(
        &h.response_txs[0],
        edit_accepted(accepted(1, None), two_inputs),
    )
    .await;
    event(&mut session).await;
    for (stream, value) in [
        (INPUT_STREAM_ID, 1),
        (SECOND_INPUT, 2),
        (INPUT_STREAM_ID, 3),
    ] {
        session.input.send_item(stream, item(value)).await.unwrap();
        sent_item(&mut tail).await;
    }

    // The executor persisted the first item of the first input; every acknowledgement was lost.
    drop(h.response_txs.remove(0));
    let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(
        &h.response_txs[0],
        edit_accepted(resumed_accepted(&resume, Some(0)), two_inputs),
    )
    .await;
    let mut replayed = [sent_item(&mut tail).await, sent_item(&mut tail).await];
    replayed.sort_by_key(|(stream, sequence, _)| (*stream, *sequence));
    assert_eq!(
        replayed,
        [(INPUT_STREAM_ID, 1, item(3)), (SECOND_INPUT, 0, item(2))]
    );
    assert!(
        timeout(Duration::from_millis(50), tail.next())
            .await
            .is_err()
    );
}

#[test]
#[test_timeout("10s")]
async fn a_queued_session_resumes_and_becomes_ready() {
    let mut h = harness(2);
    let mut session = connect(&h, start());
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], queued(accepted(1, None))).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::QueuedAccepted(_)
    ));
    drop(h.response_txs.remove(0));

    let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(resume.expected_epoch, 1);
    send(&h.response_txs[0], queued(resumed_accepted(&resume, None))).await;
    send(&h.response_txs[0], ready(resumed_accepted(&resume, None))).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::Accepted(_)
    ));
    session
        .input
        .send_item(INPUT_STREAM_ID, item(9))
        .await
        .unwrap();
    assert_eq!(sent_item(&mut tail).await, (INPUT_STREAM_ID, 0, item(9)));
}

#[test]
#[test_timeout("10s")]
async fn a_resume_aborted_before_its_decision_repeats_the_same_attempt() {
    let mut h = harness(3);
    let mut session = connect(&h, start());
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    drop(h.response_txs.remove(0));

    let Call::Resume(aborted, _) = call(&mut h.calls).await else {
        panic!()
    };
    h.response_txs
        .remove(0)
        .send(Err(tonic::Status::internal("recovery required")))
        .await
        .unwrap();

    let Call::Resume(repeated, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    assert_eq!(repeated, aborted);
    send(&h.response_txs[0], resumed_accepted(&repeated, None)).await;
    session
        .input
        .send_item(INPUT_STREAM_ID, item(9))
        .await
        .unwrap();
    assert_eq!(sent_item(&mut tail).await, (INPUT_STREAM_ID, 0, item(9)));
    assert!(session.events.failure().is_none());
}

#[test]
#[test_timeout("10s")]
async fn a_queued_session_that_fails_before_readiness_reports_its_completion() {
    let mut h = harness(1);
    let mut session = connect(&h, start());
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], queued(accepted(1, None))).await;
    assert!(matches!(
        event(&mut session).await,
        HttpSessionEvent::QueuedAccepted(_)
    ));
    send(&h.response_txs[0], failed()).await;
    let HttpSessionEvent::Finished(finished) = event(&mut session).await else {
        panic!("expected the completion of the invocation")
    };
    assert!(matches!(
        finished.outcome,
        Some(invocation_session_completion::Outcome::Failure(failure)) if failure.code == "failed"
    ));
}

#[test]
#[test_timeout("10s")]
async fn a_connection_outlives_more_executor_losses_than_one_exchange_may() {
    let losses = limits().max_resume_attempts + 2;
    let mut h = harness(losses + 1);
    let mut session = connect(&h, start());
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    for _ in 0..losses {
        drop(h.response_txs.remove(0));
        let Call::Resume(resume, mut tail) = call(&mut h.calls).await else {
            panic!()
        };
        send(&h.response_txs[0], resumed_accepted(&resume, None)).await;
        // The session is attached again when the executor receives a new item.
        let sequence = resume.expected_epoch - 1;
        session
            .input
            .send_item(INPUT_STREAM_ID, item(1))
            .await
            .unwrap();
        for replayed in 0..=sequence {
            assert_eq!(sent_item(&mut tail).await.1, replayed);
        }
    }
    assert!(session.events.failure().is_none());
}

/// Loses the first attachment of a connection, and then each attachment that replaces it: a
/// replacement answers `answers(epoch)` and is lost after `lifetime`. Returns the number of
/// replacements before the session gave up, at most `max`.
async fn lose_every_attachment(
    window: Duration,
    lifetime: Duration,
    max: usize,
    answers: impl Fn(u64) -> Vec<InvocationResponse>,
) -> usize {
    let mut h = harness(max + 1);
    let mut session = connect_with(
        &h,
        start(),
        HttpSessionLimits {
            retry_delay: Duration::from_millis(5),
            retry_deadline: window,
            ..limits()
        },
    );
    let Call::Start(_, _) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    send(&h.response_txs[0], stream_result()).await;
    event(&mut session).await;
    drop(h.response_txs.remove(0));
    let mut replaced = 0;
    while replaced < max {
        tokio::select! {
            biased;
            event = session.events.recv() => match event {
                Some(HttpSessionEvent::OutputItem(_)) => {}
                Some(HttpSessionEvent::Error(HttpSessionError::ResumeExhausted)) => break,
                event => panic!("unexpected event {event:?}"),
            },
            call = call(&mut h.calls) => {
                let Call::Resume(resume, _tail) = call else {
                    panic!()
                };
                let responses = h.response_txs.remove(0);
                let accepted = edit_accepted(resumed_accepted(&resume, None), |accepted| {
                    accepted.stream_mappings.push(output_mapping());
                });
                for response in [accepted].into_iter().chain(answers(resume.expected_epoch + 1)) {
                    // A session that gave up meanwhile receives no response.
                    let _ = responses.send(Ok(response)).await;
                }
                tokio::time::sleep(lifetime).await;
                replaced += 1;
            }
        }
    }
    replaced
}

#[test]
#[test_timeout("10s")]
async fn a_connection_gives_up_on_attachments_that_bring_nothing_new() {
    let window = Duration::from_millis(200);
    let max = 300;
    let replaced = lose_every_attachment(window, Duration::ZERO, max, |_| vec![]).await;
    assert!(0 < replaced && replaced < max, "{replaced} replacements");

    // A resumed attachment repeats the result that the session has already.
    let replaced =
        lose_every_attachment(window, Duration::ZERO, max, |_| vec![stream_result()]).await;
    assert!(0 < replaced && replaced < max, "{replaced} replacements");
}

#[test]
#[test_timeout("10s")]
async fn a_connection_that_progresses_survives_later_losses() {
    let window = Duration::from_millis(200);
    // Each attachment is too short to be healthy, but together they outlast the window.
    let replaced = lose_every_attachment(window, window / 5, 12, |epoch| {
        vec![stream_result(), output_bytes(epoch - 2, b"new", epoch)]
    })
    .await;
    assert_eq!(replaced, 12);
}

#[test]
#[test_timeout("10s")]
async fn an_idle_connection_that_stayed_attached_survives_a_later_loss() {
    let window = Duration::from_millis(100);
    let replaced = lose_every_attachment(window, window, 4, |_| vec![]).await;
    assert_eq!(replaced, 4);
}

/// Loses each attachment of a connection before it acknowledges the input that it persisted, which
/// only the next acceptance reports. The client sends an item to each attachment, or only to the
/// first one. Returns the number of replacements before the session gave up, at most `max`.
async fn lose_every_acknowledgement(window: Duration, max: usize, keeps_sending: bool) -> usize {
    let mut h = harness(max + 1);
    let mut session = connect_with(
        &h,
        start(),
        HttpSessionLimits {
            retry_delay: Duration::from_millis(5),
            retry_deadline: window,
            ..limits()
        },
    );
    let Call::Start(_, mut tail) = call(&mut h.calls).await else {
        panic!()
    };
    send(&h.response_txs[0], accepted(1, None)).await;
    event(&mut session).await;
    let mut persisted = None;
    for replaced in 0..=max {
        let responses = h.response_txs.remove(0);
        if replaced > 0 {
            let resume = tokio::select! {
                biased;
                event = session.events.recv() => {
                    assert!(matches!(
                        event,
                        Some(HttpSessionEvent::Error(HttpSessionError::ResumeExhausted))
                    ));
                    return replaced - 1;
                }
                call = call(&mut h.calls) => {
                    let Call::Resume(resume, resumed_tail) = call else {
                        panic!()
                    };
                    tail = resumed_tail;
                    resume
                }
            };
            // A session that gave up meanwhile receives no response.
            let _ = responses
                .send(Ok(resumed_accepted(&resume, persisted)))
                .await;
        }
        if replaced == 0 || keeps_sending {
            session
                .input
                .send_item(INPUT_STREAM_ID, item(7))
                .await
                .unwrap();
            let (_, sequence, _) = sent_item(&mut tail).await;
            assert!(persisted.is_none_or(|persisted| persisted < sequence));
            persisted = Some(sequence);
        }
        tokio::time::sleep(window / 5).await;
    }
    max
}

#[test]
#[test_timeout("10s")]
async fn input_that_only_an_acceptance_reports_is_progress_once() {
    let window = Duration::from_millis(200);
    let replaced = lose_every_acknowledgement(window, 12, true).await;
    assert_eq!(replaced, 12);

    let replaced = lose_every_acknowledgement(window, 100, false).await;
    assert!(0 < replaced && replaced < 100, "{replaced} replacements");
}

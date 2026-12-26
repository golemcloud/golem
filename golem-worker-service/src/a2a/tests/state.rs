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

use crate::a2a::state::{TaskView, task_view};
use crate::api::invocation::{
    InvocationBackgroundFailure, InvocationFailure, InvocationMethodResult, InvocationOutcome,
    InvocationState,
};
use golem_a2a::a2a::TaskState;
use golem_common::schema::TypedSchemaValue;
use golem_common::schema::graph::SchemaGraph;
use golem_common::schema::multimodal::{
    PartAnnotations, StandardPart, standard_multimodal_schema_type, standard_multimodal_value,
};
use golem_common::schema::schema_type::{ResultSpec, SchemaType, VariantCaseType};
use golem_common::schema::schema_value::{ResultValuePayload, SchemaValue, VariantValuePayload};
use serde_json::{Value, json};
use test_r::test;

fn case(name: &str, payload: Option<SchemaType>) -> VariantCaseType {
    VariantCaseType {
        name: name.into(),
        payload,
        metadata: Default::default(),
    }
}

/// `result<string, E>`.
fn handler_output(err: SchemaType) -> SchemaType {
    SchemaType::result(ResultSpec {
        ok: Some(Box::new(SchemaType::string())),
        err: Some(Box::new(err)),
    })
}

/// A declared error variant whose `refused` and `rejected` cases have the same payload type,
/// so only the case name can tell them apart. `rejected` is case 1.
fn error_variant() -> SchemaType {
    SchemaType::variant(vec![
        case("refused", Some(standard_multimodal_schema_type())),
        case("rejected", Some(standard_multimodal_schema_type())),
        case(
            "invalid",
            Some(SchemaType::record_from_fields([(
                "field",
                SchemaType::string(),
            )])),
        ),
        case("gone", None),
    ])
}

/// A declared error variant whose `rejected` case, case 0, has a record payload, and whose
/// `missing` case, case 1, has none.
fn record_rejection() -> SchemaType {
    SchemaType::variant(vec![
        case(
            "rejected",
            Some(SchemaType::record_from_fields([(
                "reason",
                SchemaType::string(),
            )])),
        ),
        case("missing", None),
    ])
}

/// A declared error variant whose `rejected` case, case 0, has no payload.
fn bare_rejection() -> SchemaType {
    SchemaType::variant(vec![case("rejected", None), case("other", None)])
}

/// A declared error enum whose `rejected` case is case 1.
fn error_enum() -> SchemaType {
    SchemaType::Enum {
        cases: vec!["busy".into(), "rejected".into()],
        metadata: Default::default(),
    }
}

fn method_outcome(ty: SchemaType, value: SchemaValue) -> InvocationOutcome {
    InvocationOutcome::Method(InvocationMethodResult {
        value: TypedSchemaValue::new(SchemaGraph::anonymous(ty), value)
            .try_into()
            .unwrap(),
    })
}

fn err(value: SchemaValue) -> SchemaValue {
    SchemaValue::Result(ResultValuePayload::Err {
        value: Some(Box::new(value)),
    })
}

fn variant(case: u32, payload: Option<SchemaValue>) -> SchemaValue {
    SchemaValue::Variant(VariantValuePayload {
        case,
        payload: payload.map(Box::new),
    })
}

/// A `data` part of `json`. Its text has the key order of the produced part when `json` lists
/// keys in declaration order, whether or not `serde_json` preserves order.
fn data(json: Value) -> StandardPart {
    StandardPart::Data {
        data: json.to_string(),
        annotations: PartAnnotations {
            media_type: Some("application/json".into()),
            ..Default::default()
        },
    }
}

fn completed<'a>(outcome: &'a InvocationOutcome, rejected_case: Option<u32>) -> TaskView<'a> {
    task_view(
        InvocationState::Completed,
        Some(outcome),
        true,
        rejected_case,
        false,
    )
    .unwrap()
}

#[test]
fn unfinished_and_cancelled_invocations_map_to_their_task_states() {
    for (state, expected) in [
        (InvocationState::Scheduled, TaskState::Submitted),
        (InvocationState::Pending, TaskState::Submitted),
        (InvocationState::Running, TaskState::Working),
        (InvocationState::Retrying, TaskState::Working),
        (InvocationState::Waiting, TaskState::Working),
        (InvocationState::Interrupted, TaskState::Working),
        (InvocationState::Cancelled, TaskState::Canceled),
    ] {
        let view = task_view(state, None, true, Some(1), false).unwrap();
        assert_eq!(view.state, expected, "{state:?}");
        assert_eq!(view.message, None, "{state:?}");
        assert!(view.result.is_none(), "{state:?}");
    }
}

#[test]
fn a_completed_normal_result_is_a_completed_task_with_the_ok_value() {
    let output = handler_output(error_variant());
    let outcome = method_outcome(
        output,
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::String("answer".into()))),
        }),
    );
    let view = completed(&outcome, Some(1));
    assert_eq!(view.state, TaskState::Completed);
    assert_eq!(view.message, None);
    let result = view.result.expect("a completed task has its result");
    assert_eq!(result.value, &SchemaValue::String("answer".into()));
    assert_eq!(result.ty, &SchemaType::string());
}

#[test]
fn a_handler_without_a_declared_error_completes_with_its_whole_value() {
    let outcome = method_outcome(SchemaType::string(), SchemaValue::String("answer".into()));
    let view = task_view(
        InvocationState::Completed,
        Some(&outcome),
        false,
        None,
        false,
    )
    .unwrap();
    assert_eq!(view.state, TaskState::Completed);
    assert_eq!(
        view.result.map(|result| result.value),
        Some(&SchemaValue::String("answer".into()))
    );
}

#[test]
fn only_the_rejected_case_is_rejected_and_its_multimodal_payload_is_the_message() {
    let output = handler_output(error_variant());
    let payload = || standard_multimodal_value(&[StandardPart::text("out of scope")]);

    let rejected = method_outcome(output.clone(), err(variant(1, Some(payload()))));
    let view = completed(&rejected, Some(1));
    assert_eq!(view.state, TaskState::Rejected);
    assert_eq!(view.message, Some(vec![StandardPart::text("out of scope")]));
    assert!(view.result.is_none());

    // The same payload in the case before it is another declared error.
    let refused = method_outcome(output, err(variant(0, Some(payload()))));
    let view = completed(&refused, Some(1));
    assert_eq!(view.state, TaskState::Failed);
    assert_eq!(view.message, Some(vec![StandardPart::text("out of scope")]));
}

#[test]
fn another_declared_error_fails_with_its_payload_as_one_data_part() {
    let output = handler_output(error_variant());
    let invalid = method_outcome(
        output.clone(),
        err(variant(
            2,
            Some(SchemaValue::Record {
                fields: vec![SchemaValue::String("name".into())],
            }),
        )),
    );
    let view = completed(&invalid, Some(1));
    assert_eq!(view.state, TaskState::Failed);
    assert_eq!(
        view.message,
        Some(vec![data(json!({"invalid": {"field": "name"}}))])
    );

    let gone = method_outcome(output, err(variant(3, None)));
    let view = completed(&gone, Some(1));
    assert_eq!(view.state, TaskState::Failed);
    assert_eq!(view.message, Some(vec![data(json!({"gone": null}))]));
}

#[test]
fn a_rejected_payload_that_is_not_multimodal_is_one_bare_data_part() {
    let output = handler_output(record_rejection());
    let rejected = method_outcome(
        output.clone(),
        err(variant(
            0,
            Some(SchemaValue::Record {
                fields: vec![SchemaValue::String("out of scope".into())],
            }),
        )),
    );
    let view = completed(&rejected, Some(0));
    assert_eq!(view.state, TaskState::Rejected);
    assert_eq!(
        view.message,
        Some(vec![data(json!({"reason": "out of scope"}))])
    );
}

#[test]
fn a_rejected_case_without_a_payload_is_rejected_without_a_message() {
    let output = handler_output(bare_rejection());
    let rejected = method_outcome(output.clone(), err(variant(0, None)));
    let view = completed(&rejected, Some(0));
    assert_eq!(view.state, TaskState::Rejected);
    assert_eq!(view.message, None);

    let other = method_outcome(output, err(variant(1, None)));
    let view = completed(&other, Some(0));
    assert_eq!(view.state, TaskState::Failed);
    assert_eq!(view.message, Some(vec![data(json!({"other": null}))]));
}

#[test]
fn the_rejected_case_of_an_enum_is_rejected_without_a_message() {
    let output = handler_output(error_enum());
    let rejected = method_outcome(output.clone(), err(SchemaValue::Enum { case: 1 }));
    let view = completed(&rejected, Some(1));
    assert_eq!(view.state, TaskState::Rejected);
    assert_eq!(view.message, None);

    let busy = method_outcome(output, err(SchemaValue::Enum { case: 0 }));
    let view = completed(&busy, Some(1));
    assert_eq!(view.state, TaskState::Failed);
    assert_eq!(view.message, Some(vec![data(json!({"busy": null}))]));
}

#[test]
fn a_failed_invocation_fails_with_its_error_as_text() {
    for error in ["escaped exception: boom", "trap: unreachable executed"] {
        let outcome = InvocationOutcome::Failure(InvocationFailure {
            error: error.into(),
        });
        let view = task_view(
            InvocationState::Failed,
            Some(&outcome),
            true,
            Some(1),
            false,
        )
        .unwrap();
        assert_eq!(view.state, TaskState::Failed);
        assert_eq!(view.message, Some(vec![StandardPart::text(error)]));
    }
}

#[test]
fn a_result_before_a_background_failure_decides_the_task() {
    let output = handler_output(error_enum());
    let rejected = TypedSchemaValue::new(
        SchemaGraph::anonymous(output),
        err(SchemaValue::Enum { case: 1 }),
    );
    let outcome = InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure {
        value: Some(rejected.try_into().unwrap()),
        error: "the agent failed afterwards".into(),
    });
    let view = task_view(
        InvocationState::BackgroundFailed,
        Some(&outcome),
        true,
        Some(1),
        false,
    )
    .unwrap();
    assert_eq!(view.state, TaskState::Rejected);
    assert_eq!(view.message, None);
}

#[test]
fn an_open_input_promise_makes_only_an_unfinished_task_input_required() {
    let returned = method_outcome(
        handler_output(error_enum()),
        SchemaValue::Result(ResultValuePayload::Ok {
            value: Some(Box::new(SchemaValue::String("answer".into()))),
        }),
    );
    let failed = InvocationOutcome::Failure(InvocationFailure {
        error: "trap".into(),
    });
    for (state, outcome, expected) in [
        (InvocationState::Scheduled, None, TaskState::InputRequired),
        (InvocationState::Pending, None, TaskState::InputRequired),
        (InvocationState::Running, None, TaskState::InputRequired),
        (InvocationState::Waiting, None, TaskState::InputRequired),
        (InvocationState::Retrying, None, TaskState::InputRequired),
        (InvocationState::Interrupted, None, TaskState::InputRequired),
        (
            InvocationState::Completed,
            Some(&returned),
            TaskState::Completed,
        ),
        (InvocationState::Cancelled, None, TaskState::Canceled),
        (InvocationState::Failed, Some(&failed), TaskState::Failed),
    ] {
        let view = task_view(state, outcome, true, Some(1), true).unwrap();
        assert_eq!(view.state, expected, "{state:?}");
    }
    let background = InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure {
        value: Some(
            TypedSchemaValue::new(
                SchemaGraph::anonymous(handler_output(error_enum())),
                err(SchemaValue::Enum { case: 0 }),
            )
            .try_into()
            .unwrap(),
        ),
        error: "the agent failed afterwards".into(),
    });
    let view = task_view(
        InvocationState::BackgroundFailed,
        Some(&background),
        true,
        Some(1),
        true,
    )
    .unwrap();
    assert_eq!(view.state, TaskState::Failed);
}

#[test]
fn a_finished_invocation_without_its_result_is_an_error() {
    let failure = InvocationOutcome::Failure(InvocationFailure {
        error: "trap".into(),
    });
    let no_value = InvocationOutcome::BackgroundFailure(InvocationBackgroundFailure {
        value: None,
        error: "the agent failed".into(),
    });
    for (state, outcome) in [
        (InvocationState::Completed, None),
        (InvocationState::Completed, Some(&failure)),
        (InvocationState::BackgroundFailed, Some(&no_value)),
        (InvocationState::Failed, None),
    ] {
        assert!(
            task_view(state, outcome, true, Some(1), false).is_err(),
            "{state:?} with {outcome:?}"
        );
    }
    let mismatched = method_outcome(handler_output(record_rejection()), err(variant(0, None)));
    assert!(
        task_view(
            InvocationState::Completed,
            Some(&mismatched),
            true,
            Some(0),
            false
        )
        .is_err()
    );
    for value in [
        SchemaValue::Result(ResultValuePayload::Err { value: None }),
        SchemaValue::Result(ResultValuePayload::Ok { value: None }),
    ] {
        let mismatched = method_outcome(handler_output(record_rejection()), value);
        assert!(
            task_view(
                InvocationState::Completed,
                Some(&mismatched),
                true,
                Some(0),
                false
            )
            .is_err()
        );
    }
}

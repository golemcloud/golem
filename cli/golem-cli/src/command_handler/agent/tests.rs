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

use super::{
    AgentListCursor, AgentListMode, AgentUpdateMode, PageScanGrant, PageScanRequest, ScanCursor,
    apply_list_mode_filter, check_oplog_output_format, is_selected_update_attempt,
    parse_agent_id_address, parse_agent_key, parse_method_argument_schema_value,
    parse_method_parameters_with_error_table, pending_update_progress, read_page,
    redeploy_parameters, render_revert_command, split_agent_id, validate_ordinary_agent_type,
};
use crate::agent_id_display::SourceLanguage;
use crate::context::GlobalEnvironmentSelector;
use crate::model::environment::EnvironmentReference;
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentMode, AgentTypeName, ParsedAgentKey, Snapshotting};
use golem_common::model::application::{ApplicationId, ApplicationName};
use golem_common::model::component::{ComponentDto, ComponentId, ComponentName, ComponentRevision};
use golem_common::model::component_metadata::ComponentMetadata;
use golem_common::model::environment::{EnvironmentId, EnvironmentName};
use golem_common::model::{AgentFilter, FilterComparator, OplogIndex, StringFilterComparator};
use golem_common::schema::agent::{
    AgentConstructorSchema, AgentMethodSchema, AgentTypeSchema, InputSchema, NamedField,
    OutputSchema,
};
use golem_common::schema::schema_type::{NamedFieldType, VariantCaseType};
use golem_common::schema::{SchemaGraph, SchemaType, SchemaTypeDef, SchemaValue, TypeId};
use golem_schema::Empty;
use itertools::Itertools;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use test_r::test;

/// Reads every page of `components` (name and item count) with pages of `count`, over a fake
/// scan whose scan cursor is the index of the next item and which grants `calls` scanning
/// calls per page. Gives each page's items and cursor, each scan's component position and
/// scan cursor, and the request of each page's first call.
async fn read_all_pages(
    components: &[(&str, usize)],
    count: u64,
    calls: u64,
) -> (
    Vec<(Vec<String>, Option<String>)>,
    Vec<(usize, Option<String>)>,
    Vec<PageScanRequest>,
) {
    let names = components
        .iter()
        .map(|(name, _)| (ComponentId::new(), *name))
        .collect::<Vec<_>>();
    let mut pages = Vec::new();
    let mut scans = Vec::new();
    let mut first_requests = Vec::new();
    let mut cursor = None::<AgentListCursor>;
    loop {
        let mut first_request = None;
        let (items, next) = read_page(
            &names,
            cursor.as_ref(),
            count,
            async |position, scan_cursor: Option<ScanCursor>, limit, request| {
                first_request.get_or_insert(request);
                scans.push((position, scan_cursor.as_ref().map(ToString::to_string)));
                let (name, len) = components[position];
                let start = scan_cursor.map_or(0, |cursor| cursor.as_str().parse().unwrap());
                let end = (start + limit as usize).min(len);
                let items = (start..end).map(|item| format!("{name}#{item}")).collect();
                let next = (end < len).then(|| ScanCursor::new(end.to_string()));
                Ok((items, next, Some(grant(calls, 1_000, 60_000))))
            },
        )
        .await
        .unwrap();
        first_requests.extend(first_request);
        pages.push((items, next.clone()));
        let Some(next) = next else {
            return (pages, scans, first_requests);
        };
        cursor = Some(AgentListCursor::decode(&next).unwrap());
        assert!(pages.len() < 100, "the pages do not end");
    }
}

#[test]
async fn a_page_that_ends_a_component_at_its_limit_names_the_next_component() {
    let (pages, scans, _) = read_all_pages(&[("a:x", 2), ("b:y", 3)], 2, 10).await;
    assert_eq!(
        pages
            .iter()
            .map(|(items, cursor)| (items.clone(), cursor.is_some()))
            .collect::<Vec<_>>(),
        vec![
            (vec!["a:x#0".to_string(), "a:x#1".to_string()], true),
            (vec!["b:y#0".to_string(), "b:y#1".to_string()], true),
            (vec!["b:y#2".to_string()], false),
        ]
    );
    // The cursor for an unscanned type starts it at its beginning; no scan asks for 0 items.
    assert_eq!(
        scans,
        vec![(0, None), (1, None), (1, Some("2".to_string()))]
    );

    // The last component ending at the limit ends the pages.
    let (pages, _, _) = read_all_pages(&[("a:x", 1), ("b:y", 1)], 2, 10).await;
    assert_eq!(
        pages,
        vec![(vec!["a:x#0".to_string(), "b:y#0".to_string()], None)]
    );
}

#[test]
async fn page_reaches_the_second_component_of_a_moved_type() {
    let names = [(ComponentId::new(), "T"), (ComponentId::new(), "T")];
    let scan = async |position, _: Option<ScanCursor>, _, _| {
        Ok((vec![position], None, Some(grant(10, 1_000, 60_000))))
    };
    let (first, token) = read_page(&names, None, 1, scan).await.unwrap();
    let cursor = AgentListCursor::decode(token.as_deref().unwrap()).unwrap();
    let (second, end) = read_page(&names, Some(&cursor), 1, scan).await.unwrap();
    assert_eq!((first, second, end), (vec![0], vec![1], None));
}

fn grant(calls: u64, keys: u64, millis: u64) -> PageScanGrant {
    PageScanGrant {
        calls,
        keys,
        millis,
    }
}

/// Runs `future` on a runtime whose clock moves only when the test advances it.
fn paused<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(future)
}

/// A listing type of one fake page: the call lists `items` agents, takes `millis` on the
/// test clock, and gives `grant`, or no grant for a type that the server does not find. With
/// `cut`, the call ends with a scan cursor.
#[derive(Clone, Copy)]
struct FakeType {
    items: usize,
    millis: u64,
    grant: Option<PageScanGrant>,
    cut: bool,
}

fn scanned(millis: u64, grant: PageScanGrant) -> FakeType {
    FakeType {
        items: 0,
        millis,
        grant: Some(grant),
        cut: false,
    }
}

fn not_found(millis: u64) -> FakeType {
    FakeType {
        items: 0,
        millis,
        grant: None,
        cut: false,
    }
}

/// The items of a fake page, its cursor as the position and scan cursor of each type that it
/// names, and the position and request of each call.
type FakePage = (
    Vec<String>,
    Option<Vec<(usize, String)>>,
    Vec<(usize, PageScanRequest)>,
);

/// One page of `count` over `types`, on the paused clock.
fn read_fake_page(types: &[FakeType], count: u64) -> FakePage {
    let names = (0..types.len())
        .map(|position| (ComponentId::new(), format!("t{position}")))
        .collect::<Vec<_>>();
    let scans = names
        .iter()
        .map(|(component, name)| (*component, name.as_str()))
        .collect::<Vec<_>>();
    let mut requests = Vec::new();
    let (items, cursor) = paused(read_page(
        &scans,
        None,
        count,
        async |position, _, _, request| {
            requests.push((position, request));
            let fake = types[position];
            tokio::time::advance(std::time::Duration::from_millis(fake.millis)).await;
            let items = (0..fake.items)
                .map(|item| format!("t{position}#{item}"))
                .collect();
            let next = fake.cut.then(|| ScanCursor::new(format!("cut{position}")));
            Ok((items, next, fake.grant))
        },
    ))
    .unwrap();
    let cursor = cursor.map(|cursor| {
        let cursor = AgentListCursor::decode(&cursor).unwrap();
        names
            .iter()
            .enumerate()
            .filter_map(|(position, (component, name))| {
                cursor
                    .resume_at(*component, &AgentTypeName(name.clone()))
                    .map(|scan_cursor| (position, scan_cursor.to_string()))
            })
            .collect()
    });
    (items, cursor, requests)
}

fn positions(requests: &[(usize, PageScanRequest)]) -> Vec<usize> {
    requests.iter().map(|(position, _)| *position).collect()
}

fn sent_millis(requests: &[(usize, PageScanRequest)]) -> Vec<u64> {
    requests.iter().map(|(_, request)| request.millis).collect()
}

fn sentinels(positions: impl IntoIterator<Item = usize>) -> Option<Vec<(usize, String)>> {
    Some(
        positions
            .into_iter()
            .map(|position| (position, String::new()))
            .collect(),
    )
}

#[test]
fn a_page_makes_at_most_the_granted_number_of_scanning_calls() {
    let (items, cursor, requests) = read_fake_page(&[scanned(0, grant(3, 100, 1_000)); 5], 50);
    assert!(items.is_empty());
    assert_eq!(positions(&requests), vec![0, 1, 2]);
    assert_eq!(cursor, sentinels([3, 4]));
}

#[test]
fn a_page_sends_the_time_left_and_stops_at_its_deadline() {
    let (_, cursor, requests) = read_fake_page(&[scanned(40, grant(10, 100, 100)); 5], 50);
    assert_eq!(sent_millis(&requests), vec![u64::MAX, 60, 20]);
    assert_eq!(cursor, sentinels([3, 4]));
}

#[test]
fn a_later_grant_tightens_the_call_limit() {
    let types = [
        scanned(0, grant(10, 100, 1_000)),
        scanned(0, grant(2, 100, 1_000)),
        scanned(0, grant(10, 100, 1_000)),
        scanned(0, grant(10, 100, 1_000)),
    ];
    let (_, cursor, requests) = read_fake_page(&types, 50);
    assert_eq!(positions(&requests), vec![0, 1]);
    assert_eq!(cursor, sentinels([2, 3]));
}

#[test]
fn a_later_grant_tightens_the_deadline_from_the_start_of_its_call() {
    let types = [
        scanned(10, grant(10, 100, 100)),
        scanned(10, grant(10, 100, 30)),
        scanned(10, grant(10, 100, 100)),
    ];
    let (_, _, requests) = read_fake_page(&types, 50);
    assert_eq!(sent_millis(&requests), vec![u64::MAX, 90, 20]);
}

#[test]
fn the_deadline_runs_from_the_page_start() {
    let types = [
        not_found(30),
        not_found(30),
        scanned(30, grant(10, 100, 100)),
        scanned(0, grant(10, 100, 100)),
    ];
    let (_, _, requests) = read_fake_page(&types, 50);
    assert_eq!(
        sent_millis(&requests),
        vec![u64::MAX, u64::MAX, u64::MAX, 10]
    );
}

#[test]
fn a_page_past_its_deadline_starts_no_type_that_would_not_be_found() {
    // The deadline passes during a type that is not found, which gives no grant.
    let types = [
        scanned(0, grant(10, 100, 50)),
        not_found(60),
        not_found(0),
        not_found(0),
    ];
    let (_, cursor, requests) = read_fake_page(&types, 50);
    assert_eq!(positions(&requests), vec![0, 1]);
    assert_eq!(cursor, sentinels([2, 3]));
}

/// A failed call fails the page: the page makes no further call, and the caller reads the
/// page again with the same cursor.
#[test]
async fn a_failed_call_fails_the_page() {
    let names = [
        (ComponentId::new(), "a"),
        (ComponentId::new(), "b"),
        (ComponentId::new(), "c"),
    ];
    let mut calls = 0;
    let result = read_page(&names, None, 50, async |position, _, _, _| {
        calls += 1;
        if position == 1 {
            anyhow::bail!("no executor");
        }
        Ok((vec![position], None, Some(grant(10, 100, 1_000))))
    })
    .await;
    assert!(result.is_err());
    assert_eq!(calls, 2);
}

#[test]
fn a_page_of_types_that_are_not_found_ends_the_listing() {
    let (items, cursor, requests) = read_fake_page(&[not_found(0); 3], 50);
    assert!(items.is_empty());
    assert_eq!(positions(&requests), vec![0, 1, 2]);
    assert_eq!(cursor, None);
}

#[test]
fn a_type_that_is_not_found_is_not_a_scanning_call() {
    let types = [
        scanned(0, grant(2, 100, 1_000)),
        not_found(0),
        scanned(0, grant(2, 100, 1_000)),
        scanned(0, grant(2, 100, 1_000)),
    ];
    let (_, cursor, requests) = read_fake_page(&types, 50);
    assert_eq!(positions(&requests), vec![0, 1, 2]);
    assert_eq!(cursor, sentinels([3]));
}

#[test]
fn a_cut_type_keeps_its_scan_cursor_and_the_later_types_start_again() {
    let mut types = [scanned(0, grant(10, 100, 1_000)); 4];
    types[1].cut = true;
    let (_, cursor, requests) = read_fake_page(&types, 50);
    assert_eq!(positions(&requests), vec![0, 1]);
    assert_eq!(
        cursor,
        Some(vec![
            (1, "cut1".to_string()),
            (2, String::new()),
            (3, String::new())
        ])
    );
}

#[test]
fn a_last_type_that_ends_at_the_call_limit_ends_the_listing() {
    let (_, cursor, requests) = read_fake_page(&[scanned(0, grant(2, 100, 1_000)); 2], 50);
    assert_eq!(positions(&requests), vec![0, 1]);
    assert_eq!(cursor, None);
}

#[test]
fn a_page_that_reaches_its_count_at_the_call_limit_names_the_next_type() {
    let mut types = [scanned(0, grant(1, 100, 1_000)); 2];
    types[0].items = 2;
    let (items, cursor, requests) = read_fake_page(&types, 2);
    assert_eq!(items, vec!["t0#0".to_string(), "t0#1".to_string()]);
    assert_eq!(positions(&requests), vec![0]);
    assert_eq!(cursor, sentinels([1]));
}

#[test]
async fn every_page_starts_without_the_limits_of_the_page_before() {
    let (pages, _, first_requests) =
        read_all_pages(&[("a", 3), ("b", 0), ("c", 2), ("d", 0), ("e", 1)], 2, 2).await;
    assert_eq!(
        pages
            .iter()
            .flat_map(|(items, _)| items.clone())
            .collect::<Vec<_>>(),
        vec!["a#0", "a#1", "a#2", "c#0", "c#1", "e#0"]
    );
    assert!(pages.len() > 2);
    assert_eq!(first_requests, vec![PageScanRequest::FIRST; pages.len()]);
}

/// A page whose calls reach executors with other page settings sends the key share of the
/// first grant, so a later executor with a larger share scans only that share.
#[test]
fn a_page_sends_its_key_share_to_every_executor() {
    let names = (0..10)
        .map(|position| (ComponentId::new(), format!("t{position}")))
        .collect::<Vec<_>>();
    let scans = names
        .iter()
        .map(|(component, name)| (*component, name.as_str()))
        .collect::<Vec<_>>();
    let mut sent_keys = Vec::new();
    let mut examined = 0u64;
    let (_, cursor) = paused(read_page(
        &scans,
        None,
        50,
        async |position, _, _, request| {
            sent_keys.push(request.keys);
            let (calls, keys) = if position < 9 {
                (10, 9_000)
            } else {
                (1, 90_000)
            };
            let granted = request.keys.min(100_000u64.div_ceil(calls));
            examined += keys.min(granted);
            let next = (keys > granted).then(|| ScanCursor::new("more".to_string()));
            Ok((Vec::<()>::new(), next, Some(grant(calls, granted, 5_000))))
        },
    ))
    .unwrap();
    assert_eq!(sent_keys[0], u64::MAX);
    assert_eq!(&sent_keys[1..], &[10_000; 9]);
    assert_eq!(examined, 91_000);
    assert!(cursor.is_some());
}

#[test]
fn a_component_name_finds_its_implementer_unless_two_components_had_it() {
    let component = counter_component();
    let implementer = |name: &str, component_id: ComponentId, agent_type: &str| {
        let mut declaration = component.metadata.agent_types[0].declaration.clone();
        declaration.type_name = AgentTypeName(agent_type.into());
        golem_common::model::agent::DeployedRegisteredAgentType {
            type_id: golem_common::model::type_id::TypeId::try_from(1u32).unwrap(),
            agent_type: declaration,
            implemented_by: golem_common::model::agent::RegisteredAgentTypeImplementer {
                component_id,
                component_revision: component.revision,
                component_name: name.to_string(),
                account_id: component.account_id,
                account_email: golem_common::model::account::AccountEmail::new("owner@example.com"),
            },
            webhook_prefix_authority_and_path: None,
        }
    };
    let (first, second, renamed) = (ComponentId::new(), ComponentId::new(), ComponentId::new());
    let historical = vec![
        implementer("app:first", first, "Moved"),
        implementer("app:second", second, "Moved"),
        implementer("app:twice", renamed, "Other"),
        implementer("app:twice", ComponentId::new(), "Other"),
    ];
    let owner = |name: Option<&str>, agent_type: &str| match super::row_owner(
        &historical,
        Some(&AgentTypeName(agent_type.into())),
        name.map(|name| ComponentName(name.into())).as_ref(),
    ) {
        super::RowOwner::Named(implementer) => {
            format!("{}", implementer.implemented_by.component_id)
        }
        other => format!("{other:?}"),
    };
    // Agents listed with a component-name filter get their owner without a lookup.
    assert_eq!(owner(Some("app:first"), "Moved"), first.to_string());
    assert_eq!(owner(Some("app:second"), "Moved"), second.to_string());
    assert_eq!(owner(Some("app:twice"), "Other"), "Unknown");
    assert_eq!(owner(Some("app:first"), "Other"), "Unknown");
    assert_eq!(owner(None, "Moved"), "LookUp");

    let target =
        |agent_types: Vec<&str>, component_name_filter: Option<&str>| super::AgentListTarget {
            component: component.clone(),
            agent_types: agent_types
                .into_iter()
                .map(|agent_type| AgentTypeName(agent_type.into()))
                .collect(),
            component_name_filter: component_name_filter.map(|name| ComponentName(name.into())),
            historical: std::sync::Arc::new(historical.clone()),
        };
    let targets = [
        target(vec!["Moved"], None),
        target(vec!["Other"], Some("app:twice")),
    ];
    assert_eq!(
        super::page_scans(&targets)
            .iter()
            .map(|scan| (
                scan.component_id,
                scan.agent_type.0.as_str(),
                scan.component_name.0.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            (first, "Moved", "app:first"),
            (second, "Moved", "app:second"),
            (component.id, "Other", "app:twice"),
        ]
    );
}

#[test]
fn await_update_attempt_filter_ignores_earlier_same_target_outcomes() {
    let selected = OplogIndex::from_u64(11);
    assert!(!is_selected_update_attempt(
        Some(OplogIndex::from_u64(10)),
        selected,
    ));
    assert!(is_selected_update_attempt(
        Some(OplogIndex::from_u64(11)),
        selected,
    ));
    assert!(!is_selected_update_attempt(
        Some(OplogIndex::from_u64(12)),
        selected,
    ));
    assert!(!is_selected_update_attempt(None, selected));
}

#[test]
fn pending_update_progress_identifies_exact_attempt() {
    let progress =
        pending_update_progress(ComponentRevision::new(3).unwrap(), OplogIndex::from_u64(17));
    assert_eq!(
        strip_ansi_escapes::strip_str(progress),
        "to revision 3 for attempt index 17 is still pending"
    );
}

#[test]
fn update_mode_exposes_only_automatic_and_manual() {
    assert_eq!(
        "auto".parse::<AgentUpdateMode>().unwrap(),
        AgentUpdateMode::Automatic
    );
    assert_eq!(
        "manual".parse::<AgentUpdateMode>().unwrap(),
        AgentUpdateMode::Manual
    );
    assert!(
        "snapshot-assisted-automatic"
            .parse::<AgentUpdateMode>()
            .is_err()
    );
}

#[test]
fn revert_command_preserves_scope_and_shell_sensitive_arguments() {
    let environment = EnvironmentReference::ApplicationEnvironment {
        application_name: ApplicationName("my app".to_string()),
        environment_name: EnvironmentName("staging env".to_string()),
    };
    let command = render_revert_command(
        "/opt/Golem CLI/golem",
        Some("team profile"),
        None,
        Some(&environment),
        "MyAgent(\"a b's\")",
    );

    assert_eq!(
        shlex::split(&command).unwrap(),
        vec![
            "/opt/Golem CLI/golem",
            "--profile",
            "team profile",
            "agent",
            "revert",
            "my app/staging env/MyAgent(\"a b's\")",
            "--number-of-invocations",
            "1",
        ]
    );
    assert!(!command.contains("--yes"));
}

#[test]
fn revert_command_preserves_global_environment_selector() {
    let short_environment = EnvironmentReference::Environment {
        environment_name: EnvironmentName("staging env".to_string()),
    };
    let full_environment = EnvironmentReference::ApplicationEnvironment {
        application_name: ApplicationName("another app".to_string()),
        environment_name: EnvironmentName("production".to_string()),
    };
    let agent_id = "MyAgent(\"id\")";

    for selector in [
        GlobalEnvironmentSelector::Environment(short_environment),
        GlobalEnvironmentSelector::Environment(full_environment),
        GlobalEnvironmentSelector::Local,
        GlobalEnvironmentSelector::Cloud,
    ] {
        let command = render_revert_command("golem", None, Some(&selector), None, agent_id);
        let args = shlex::split(&command).unwrap();

        assert!(!args.contains(&"--profile".to_string()));

        match selector {
            GlobalEnvironmentSelector::Environment(environment) => {
                assert!(args.windows(2).any(|args| {
                    args == ["--environment".to_string(), environment.to_string()]
                }));
            }
            GlobalEnvironmentSelector::Local => assert!(args.contains(&"--local".to_string())),
            GlobalEnvironmentSelector::Cloud => assert!(args.contains(&"--cloud".to_string())),
        }
        assert!(args.contains(&agent_id.to_string()));
    }
}

#[test]
fn apply_list_mode_filter_default_durable_with_no_filters_injects_durable() {
    let result = apply_list_mode_filter(vec![], AgentListMode::Durable);
    assert_eq!(result, vec!["mode == durable".to_string()]);
}

#[test]
fn apply_list_mode_filter_default_durable_with_other_filters_prepends_durable() {
    let result =
        apply_list_mode_filter(vec!["status = Running".to_string()], AgentListMode::Durable);
    assert_eq!(
        result,
        vec![
            "mode == durable".to_string(),
            "status = Running".to_string()
        ]
    );
}

#[test]
fn apply_list_mode_filter_ephemeral_injects_ephemeral() {
    let result = apply_list_mode_filter(vec![], AgentListMode::Ephemeral);
    assert_eq!(result, vec!["mode == ephemeral".to_string()]);
}

#[test]
fn apply_list_mode_filter_all_does_not_inject() {
    let input = vec!["status = Running".to_string()];
    let result = apply_list_mode_filter(input.clone(), AgentListMode::All);
    assert_eq!(result, input);
}

#[test]
fn apply_list_mode_filter_does_not_override_user_supplied_mode_filter() {
    let input = vec!["mode == ephemeral".to_string()];
    let result = apply_list_mode_filter(input.clone(), AgentListMode::Durable);
    assert_eq!(result, input);
}

#[test]
fn apply_list_mode_filter_user_mode_filter_case_insensitive() {
    let input = vec!["mode == EPHEMERAL".to_string()];
    let result = apply_list_mode_filter(input.clone(), AgentListMode::Durable);
    assert_eq!(result, input);
}

#[test]
fn apply_list_mode_filter_finds_user_mode_filter_inside_compound_filters() {
    for filter in [
        "(mode == ephemeral)",
        "status == Idle or mode == ephemeral",
        "not mode == durable",
    ] {
        let input = vec!["status == Running".to_string(), filter.to_string()];
        let result = apply_list_mode_filter(input.clone(), AgentListMode::Durable);
        assert_eq!(result, input, "filter: {filter}");
    }
}

fn test_agent_type_schema(mode: AgentMode) -> AgentTypeSchema {
    AgentTypeSchema {
        kind: golem_common::schema::agent::AgentTypeKind::Regular,
        type_name: AgentTypeName("repl-agent".to_string()),
        description: String::new(),
        source_language: String::new(),
        schema: SchemaGraph::empty(),
        constructor: AgentConstructorSchema {
            name: None,
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
        },
        methods: vec![AgentMethodSchema {
            name: "run".to_string(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::Parameters(vec![]),
            output_schema: OutputSchema::Unit,
            http_endpoint: vec![],
            read_only: None,
        }],
        dependencies: vec![],
        mode,
        serial: true,
        http_mount: None,
        snapshotting: Snapshotting::Disabled(Empty {}),
        config: vec![],
        a2a: None,
    }
}

#[test]
fn method_arguments_are_every_declared_field() {
    let mut agent_type = test_agent_type_schema(AgentMode::Durable);
    agent_type.methods[0].input_schema = InputSchema::Parameters(vec![
        NamedField::user_supplied("name", SchemaType::string()),
        NamedField::user_supplied("count", SchemaType::u32()),
    ]);
    for language in [
        SourceLanguage::TypeScript,
        SourceLanguage::Rust,
        SourceLanguage::Scala,
        SourceLanguage::MoonBit,
        SourceLanguage::Go,
    ] {
        let arguments = ["\"alice\"", "7"].map(str::to_string).to_vec();
        assert_eq!(
            parse_method_parameters_with_error_table(&agent_type, "run", arguments, &language)
                .unwrap(),
            SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("alice".to_string()),
                    SchemaValue::U32(7)
                ],
            },
        );
    }
    // A declared field is never left out: too few arguments are refused.
    assert!(
        parse_method_parameters_with_error_table(
            &agent_type,
            "run",
            vec!["\"alice\"".to_string()],
            &SourceLanguage::TypeScript,
        )
        .is_err()
    );
    agent_type.methods[0].input_schema = InputSchema::Parameters(vec![]);
    assert_eq!(
        parse_method_parameters_with_error_table(
            &agent_type,
            "run",
            vec![],
            &SourceLanguage::TypeScript,
        )
        .unwrap(),
        SchemaValue::Record { fields: vec![] },
    );
}

#[test]
fn ordinary_create_and_invoke_reject_http_routers_by_kind() {
    let regular = test_agent_type_schema(AgentMode::Durable);
    validate_ordinary_agent_type(&regular).unwrap();

    let mut router = regular;
    router.kind = golem_common::schema::agent::AgentTypeKind::HttpRouter;
    router.type_name = AgentTypeName("OrdinaryLookingName".to_string());
    let error = validate_ordinary_agent_type(&router)
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("HTTP router 'OrdinaryLookingName'"),
        "{error}"
    );
    assert!(error.contains("cannot be created or invoked"), "{error}");
}

#[test]
fn test_split_agent_id() {
    assert_eq!(split_agent_id("a"), vec!["a"]);
    assert_eq!(split_agent_id("a()"), vec!["a()"]);
    assert_eq!(split_agent_id("a(\"///\")"), vec!["a(\"///\")"]);
    assert_eq!(split_agent_id("a/b"), vec!["a", "b"]);
    assert_eq!(split_agent_id("a/b()"), vec!["a", "b()"]);
    assert_eq!(split_agent_id("a/b(\"///\")"), vec!["a", "b(\"///\")"]);
    assert_eq!(split_agent_id("a/b/c"), vec!["a", "b", "c"]);
    assert_eq!(split_agent_id("a/b/c()"), vec!["a", "b", "c()"]);
    assert_eq!(split_agent_id("a/b/c(\"/\")"), vec!["a", "b", "c(\"/\")"]);
    assert_eq!(split_agent_id("/"), vec!["", ""]);
    assert_eq!(split_agent_id("a(/"), vec!["a(/"]);
}

#[test]
fn id_addresses_are_a_bare_uuid_or_a_type_with_a_bracketed_uuid() {
    let id = golem_common::model::AgentId::from_parts(7, 42);
    assert_eq!(parse_agent_id_address(&id.to_string()), Some((None, id)));
    assert_eq!(
        parse_agent_id_address(&format!("Counter[{id}]")),
        Some((Some("Counter".to_string()), id))
    );
    assert_eq!(
        parse_agent_id_address(&format!("Counter(\"a\")[{id}]")),
        None
    );
    assert_eq!(parse_agent_id_address("Counter(\"[x]\")"), None);
    assert_eq!(parse_agent_id_address("Counter[not-a-uuid]"), None);
    assert_eq!(parse_agent_id_address(&format!("[{id}]")), None);
}

#[test]
fn environment_application_and_account_prefixes_split_off_key_and_id_addresses() {
    let id = golem_common::model::AgentId::from_parts(7, 42);
    let typed_id = format!("Counter[{id}]");
    let bare_id = id.to_string();
    let key = r#"Counter("a/b")"#;
    for (address, agent) in [
        (typed_id.as_str(), Some((Some("Counter".to_string()), id))),
        (bare_id.as_str(), Some((None, id))),
        (key, None),
    ] {
        for prefix in [
            vec![],
            vec!["env"],
            vec!["app", "env"],
            vec!["me@example.com", "app", "env"],
        ] {
            let text = prefix.iter().copied().chain([address]).join("/");
            let segments = split_agent_id(&text);
            let expected_segments = prefix.iter().copied().chain([address]).collect::<Vec<_>>();
            assert_eq!(segments, expected_segments, "{text}");
            assert_eq!(
                parse_agent_id_address(segments.last().unwrap()),
                agent,
                "{text}"
            );
        }
    }
}

fn counter_component() -> ComponentDto {
    let mut agent_type = test_agent_type_schema(AgentMode::Durable);
    agent_type.type_name = AgentTypeName("CounterAgent".to_string());
    agent_type.source_language = "rust".to_string();
    agent_type.constructor.input_schema = InputSchema::Parameters(vec![
        NamedField::user_supplied("name", SchemaType::string()),
        NamedField::user_supplied("count", SchemaType::u32()),
    ]);
    ComponentDto {
        id: ComponentId(uuid::Uuid::nil()),
        revision: ComponentRevision::new(0).unwrap(),
        environment_id: EnvironmentId(uuid::Uuid::nil()),
        component_name: ComponentName("counter:main".to_string()),
        hash: Default::default(),
        wasm_hash: Default::default(),
        package_metadata: None,
        application_id: ApplicationId(uuid::Uuid::nil()),
        account_id: AccountId(uuid::Uuid::nil()),
        component_size: 0,
        created_at: jiff::Timestamp::UNIX_EPOCH,
        metadata: ComponentMetadata::from_parts(
            Default::default(),
            vec![],
            vec![agent_type],
            BTreeMap::new(),
        )
        .into(),
    }
}

#[test]
fn component_selection_includes_past_types_but_not_another_components_types() {
    let component = counter_component();
    let mut moved = component.metadata.agent_types[0].declaration.clone();
    moved.type_name = AgentTypeName("Moved".into());
    let previous = golem_common::model::agent::DeployedRegisteredAgentType {
        type_id: golem_common::model::type_id::TypeId::try_from(1u32).unwrap(),
        agent_type: moved,
        implemented_by: golem_common::model::agent::RegisteredAgentTypeImplementer {
            component_id: component.id,
            component_revision: component.revision,
            component_name: component.component_name.0.clone(),
            account_id: component.account_id,
            account_email: golem_common::model::account::AccountEmail::new("owner@example.com"),
        },
        webhook_prefix_authority_and_path: None,
    };
    let mut other = previous.clone();
    other.implemented_by.component_id = ComponentId::new();
    other.agent_type.type_name = AgentTypeName("OnlyOnOtherComponent".into());
    assert_eq!(
        super::component_agent_types(&component, &[previous, other]),
        vec![
            AgentTypeName("CounterAgent".into()),
            AgentTypeName("Moved".into())
        ]
    );
}

#[test]
fn key_addresses_name_an_agent_type_of_the_component_with_its_constructor_parameters() {
    let component = counter_component();

    let key = parse_agent_key(r#"CounterAgent("c1", 7)"#, &component).unwrap();
    assert_eq!(key.agent_type, AgentTypeName("CounterAgent".to_string()));
    assert_eq!(
        key.parameters.value(),
        &SchemaValue::Record {
            fields: vec![SchemaValue::String("c1".to_string()), SchemaValue::U32(7)],
        }
    );
    assert_eq!(key.to_string(), r#"CounterAgent("c1",7)"#);
    assert_eq!(parse_agent_key(&key.to_string(), &component), Some(key));

    for not_a_key in [
        r#"OtherAgent("c1", 7)"#,
        r#"CounterAgent("c1")"#,
        r#"CounterAgent("c1", 7)x"#,
        r#"CounterAgent("c1", "not a number")"#,
        "CounterAgent[00000007-0000-8000-8000-00000000002a]",
        "00000007-0000-8000-8000-00000000002a",
    ] {
        assert!(
            parse_agent_key(not_a_key, &component).is_none(),
            "{not_a_key} must not parse as a key"
        );
    }
}

#[test]
fn keyed_redeploy_rejects_constructor_rounding_before_mutation() {
    let name = AgentTypeName("Meter".to_string());
    let component = |field_type| {
        let mut ty = test_agent_type_schema(AgentMode::Durable);
        ty.type_name = name.clone();
        ty.constructor.input_schema =
            InputSchema::Parameters(vec![NamedField::user_supplied("reading", field_type)]);
        ComponentMetadata::from_parts(Default::default(), vec![], vec![ty], BTreeMap::new())
    };
    let old = component(SchemaType::f64());
    let stored = ParsedAgentKey::parse_parameters(&name, "16777217.0", &old)
        .unwrap()
        .canonical_parameters()
        .unwrap();
    let new = component(SchemaType::f32());
    let error = redeploy_parameters(&name, &stored, true, &new).unwrap_err();
    assert!(error.to_string().contains("redeploy would change its key"));
    assert!(redeploy_parameters(&name, &stored, true, &old).is_ok());
    assert!(redeploy_parameters(&name, "16777216.0", true, &new).is_ok());
    assert!(redeploy_parameters(&name, &stored, false, &new).is_ok());
}

#[test]
fn agent_list_filters_compare_the_key_and_the_id() {
    let id = golem_common::model::AgentId::from_parts(7, 42);
    let filters = apply_list_mode_filter(
        vec![
            r#"key == CounterAgent("c1")"#.to_string(),
            format!("id == {id}"),
        ],
        AgentListMode::Durable,
    );
    assert_eq!(
        AgentFilter::from(filters).unwrap(),
        AgentFilter::new_and(vec![
            AgentFilter::new_mode(FilterComparator::Equal, AgentMode::Durable),
            AgentFilter::new_key(
                StringFilterComparator::Equal,
                r#"CounterAgent("c1")"#.to_string()
            ),
            AgentFilter::new_id(FilterComparator::Equal, id),
        ])
    );
    assert_eq!(
        AgentFilter::from(vec![r#"key startswith "CounterAgent(""#.to_string()]).unwrap(),
        AgentFilter::new_key(
            StringFilterComparator::StartsWith,
            "CounterAgent(".to_string()
        )
    );

    for invalid in ["id == not-a-uuid", r#"name == CounterAgent("c1")"#] {
        assert!(
            AgentFilter::from(vec![invalid.to_string()]).is_err(),
            "{invalid} must be rejected"
        );
    }
}

#[test]
fn parse_method_argument_schema_value_parses_unstructured_text_inline() {
    let ty = SchemaType::text(Default::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let parsed =
        parse_method_argument_schema_value(r#"Text("hello")"#, &graph, &ty, &SourceLanguage::Rust)
            .unwrap();

    assert!(matches!(parsed, SchemaValue::Text(_)));
}

#[test]
fn parse_method_argument_schema_value_parses_unstructured_binary_data_url() {
    let ty = SchemaType::binary(Default::default());
    let graph = SchemaGraph::anonymous(ty.clone());
    let parsed = parse_method_argument_schema_value(
        r#"Binary("data:application/octet-stream;base64,SGVsbG8")"#,
        &graph,
        &ty,
        &SourceLanguage::Rust,
    )
    .unwrap();

    assert!(matches!(parsed, SchemaValue::Binary(_)));
}

// The shapes the SDKs produce for unstructured and multimodal parameters, as seen in the
// extracted agent types of the code-first test apps. The literals below are the ones used
// by the `*_with_rpc_and_all_types` integration tests, pinned here so a parser regression
// shows up without a server round-trip.

fn variant_case(name: &str, payload: SchemaType) -> VariantCaseType {
    VariantCaseType {
        name: name.to_string(),
        payload: Some(payload),
        metadata: Default::default(),
    }
}

fn unstructured_text_type() -> SchemaType {
    SchemaType::variant(vec![
        variant_case("inline", SchemaType::text(Default::default())),
        variant_case("url", SchemaType::url(Default::default())),
    ])
}

fn unstructured_binary_type() -> SchemaType {
    SchemaType::variant(vec![
        variant_case("inline", SchemaType::binary(Default::default())),
        variant_case("url", SchemaType::url(Default::default())),
    ])
}

fn multimodal_type() -> SchemaType {
    SchemaType::list(SchemaType::variant(vec![
        variant_case("Text", unstructured_text_type()),
        variant_case("Binary", unstructured_binary_type()),
    ]))
}

/// `MultimodalAdvanced<TextImageData>` with `Data` being a user-defined (named) record, as
/// the Rust SDK extracts it.
fn multimodal_advanced_graph() -> SchemaGraph {
    let data_id = TypeId("rust_code_first_rust_main.model.Data".to_string());
    SchemaGraph {
        defs: vec![SchemaTypeDef {
            id: data_id.clone(),
            name: Some("Data".to_string()),
            body: SchemaType::record(vec![
                NamedFieldType {
                    name: "id".to_string(),
                    body: SchemaType::u32(),
                    metadata: Default::default(),
                },
                NamedFieldType {
                    name: "name".to_string(),
                    body: SchemaType::string(),
                    metadata: Default::default(),
                },
            ]),
        }],
        root: SchemaType::list(SchemaType::variant(vec![
            variant_case("Text", SchemaType::string()),
            variant_case("Image", SchemaType::list(SchemaType::u8())),
            variant_case("Data", SchemaType::ref_to(data_id)),
        ])),
    }
}

fn assert_parses(language: SourceLanguage, ty: SchemaType, input: &str) {
    assert_parses_in_graph(language, SchemaGraph::anonymous(ty), input);
}

fn assert_parses_in_graph(language: SourceLanguage, graph: SchemaGraph, input: &str) {
    parse_method_argument_schema_value(input, &graph, &graph.root, &language)
        .unwrap_or_else(|err| panic!("failed to parse {input:?} as {language:?}: {err}"));
}

#[test]
fn parse_method_argument_schema_value_parses_rust_unstructured_and_multimodal_literals() {
    for input in [
        r#"Url(Url("https://example.com/foo"))"#,
        r#"Inline(Text("foo"))"#,
        r#"Inline(Text("foo", "en"))"#,
    ] {
        assert_parses(SourceLanguage::Rust, unstructured_text_type(), input);
    }
    for input in [
        r#"Url(Url("https://example.com/foo"))"#,
        r#"Inline(Binary("data:text/plain;base64,Zm9v"))"#,
    ] {
        assert_parses(SourceLanguage::Rust, unstructured_binary_type(), input);
    }
    assert_parses(
        SourceLanguage::Rust,
        multimodal_type(),
        r#"[Text(Url(Url("https://example.com/foo"))), Binary(Inline(Binary("data:text/plain;base64,Zm9v")))]"#,
    );
    assert_parses_in_graph(
        SourceLanguage::Rust,
        multimodal_advanced_graph(),
        r#"[Text("foo"), Image([1, 2, 3]), Data(Data { id: 1, name: "foo" })]"#,
    );
}

#[test]
fn parse_method_argument_schema_value_parses_ts_unstructured_and_multimodal_literals() {
    for input in [
        r#"{tag: "url", value: Url("https://example.com/foo")}"#,
        r#"{tag: "inline", value: Text("foo")}"#,
    ] {
        assert_parses(SourceLanguage::TypeScript, unstructured_text_type(), input);
    }
    for input in [
        r#"{tag: "url", value: Url("https://example.com/foo")}"#,
        r#"{tag: "inline", value: Binary("data:application/json;base64,e30")}"#,
    ] {
        assert_parses(
            SourceLanguage::TypeScript,
            unstructured_binary_type(),
            input,
        );
    }
    assert_parses(
        SourceLanguage::TypeScript,
        SchemaType::list(SchemaType::variant(vec![
            variant_case("text", unstructured_text_type()),
            variant_case("binary", unstructured_binary_type()),
        ])),
        r#"[{tag: "text", value: {tag: "inline", value: Text("data")}}, {tag: "binary", value: {tag: "url", value: Url("https://example.com/foo")}}]"#,
    );
    assert_parses(
        SourceLanguage::TypeScript,
        SchemaType::list(SchemaType::variant(vec![
            variant_case("image", SchemaType::list(SchemaType::u8())),
            variant_case("text", SchemaType::string()),
        ])),
        r#"[{tag: "text", value: "foo"}, {tag: "image", value: [1, 2, 3]}]"#,
    );
}

#[test]
fn an_oplog_file_export_needs_the_jsonl_format() {
    use crate::model::format::Format;
    use strum::IntoEnumIterator;
    let rows = [
        (Format::Json, false),
        (Format::Jsonl, true),
        (Format::PrettyJson, false),
        (Format::Yaml, false),
        (Format::PrettyYaml, false),
        (Format::Toon, false),
        (Format::Text, false),
    ];
    assert_eq!(
        rows.iter().map(|(format, _)| *format).collect::<Vec<_>>(),
        Format::iter().collect::<Vec<_>>(),
        "the table has one row for each format"
    );
    let output = std::path::Path::new("oplog.jsonl");
    rows.into_iter().for_each(|(format, accepted)| {
        assert_eq!(
            check_oplog_output_format(Some(output), format).is_ok(),
            accepted,
            "--output with {format}"
        );
        assert!(
            check_oplog_output_format(None, format).is_ok(),
            "no --output with {format}"
        );
    });
}

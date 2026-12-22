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
    Copies, RECORD_ALLOWANCE, RECORD_CAP, RecordTypes, TREE_NODE_BYTES, check_identities,
    dependency_order,
};
use crate::durable_host::runtime_image::codec::{HostResourceRecord, ImageMiss};
use test_r::test;
use wasmtime::component::ResourceType;
use wasmtime::snapshot::HandleInfo;

struct Stream;
struct Socket;
struct Pollable;

fn record(handle: u32, rep: u32, depends: &[u32]) -> HostResourceRecord {
    HostResourceRecord {
        instance: 0,
        handle,
        rep,
        recipe: "recipe".to_string(),
        payload: Vec::new(),
        depends: depends.to_vec(),
        reserved: 0,
    }
}

#[test]
fn a_child_held_at_a_lower_handle_is_recreated_after_its_parent() {
    // The resource table reuses freed slots, so a stream (rep 2, handle 1) can sit before the
    // socket it belongs to (rep 7, handle 3), and a pollable of the stream after both.
    let records = [
        record(1, 2, &[7]),
        record(2, 9, &[]),
        record(3, 7, &[]),
        record(4, 5, &[2]),
    ];

    assert_eq!(dependency_order(&records).unwrap(), vec![1, 2, 0, 3]);
}

#[test]
fn records_without_dependencies_keep_their_order() {
    let records = [record(1, 4, &[]), record(2, 1, &[]), record(3, 3, &[])];

    assert_eq!(dependency_order(&records).unwrap(), vec![0, 1, 2]);
}

#[test]
fn a_dependency_that_no_handle_holds_is_a_miss() {
    let records = [record(1, 2, &[]), record(2, 3, &[8])];

    assert!(matches!(
        dependency_order(&records),
        Err(ImageMiss::Shape(_))
    ));
}

#[test]
fn a_cycle_of_dependencies_is_a_miss() {
    let records = [record(1, 2, &[3]), record(2, 3, &[2])];

    assert!(matches!(
        dependency_order(&records),
        Err(ImageMiss::Shape(_))
    ));
}

#[test]
fn two_handles_of_one_resource_are_a_miss() {
    let records = [record(1, 2, &[]), record(2, 2, &[])];

    assert!(matches!(
        dependency_order(&records),
        Err(ImageMiss::Shape(_))
    ));
}

fn handle(index: u32, rep: u32, ty: ResourceType) -> HandleInfo {
    HandleInfo {
        instance: 0,
        index,
        table: 0,
        rep,
        ty,
    }
}

fn types(resource: ResourceType, dependencies: &[ResourceType]) -> RecordTypes {
    RecordTypes {
        resource,
        dependencies: dependencies.to_vec(),
    }
}

/// A socket at handle 1, a stream of it at handle 2 and a pollable of the stream at handle 3.
fn held() -> (Vec<HostResourceRecord>, Vec<RecordTypes>, Vec<HandleInfo>) {
    let socket = ResourceType::host::<Socket>();
    let stream = ResourceType::host::<Stream>();
    let pollable = ResourceType::host::<Pollable>();
    (
        vec![
            record(1, 10, &[]),
            record(2, 20, &[10]),
            record(3, 30, &[20]),
        ],
        vec![
            types(socket, &[]),
            types(stream, &[socket]),
            types(pollable, &[stream]),
        ],
        vec![
            handle(1, 10, socket),
            handle(2, 20, stream),
            handle(3, 30, pollable),
        ],
    )
}

fn is_miss(result: Result<(), ImageMiss>) -> bool {
    matches!(result, Err(ImageMiss::Shape(_)))
}

#[test]
fn records_that_match_the_handles_of_the_image_pass() {
    let (records, types, handles) = held();

    assert!(check_identities(&records, &types, &handles).is_ok());
}

#[test]
fn a_record_with_another_rep_than_its_handle_is_a_miss() {
    let (mut records, types, handles) = held();
    records[0].rep = 11;
    records[1].depends = vec![11];

    assert!(is_miss(check_identities(&records, &types, &handles)));
}

#[test]
fn a_record_of_another_type_than_its_handle_is_a_miss() {
    let (records, mut types, handles) = held();
    types[0].resource = ResourceType::host::<Stream>();

    assert!(is_miss(check_identities(&records, &types, &handles)));
}

#[test]
fn two_records_of_one_handle_are_a_miss() {
    let (mut records, types, handles) = held();
    records[2].handle = 2;

    assert!(is_miss(check_identities(&records, &types, &handles)));
}

#[test]
fn a_handle_without_a_record_is_a_miss() {
    let (records, types, handles) = held();

    assert!(is_miss(check_identities(
        &records[..2],
        &types[..2],
        &handles
    )));
}

#[test]
fn a_pollable_of_a_resource_of_another_type_is_a_miss() {
    // The pollable names the socket as its stream: Wasmtime would attach it, and polling it would
    // downcast the socket to a stream.
    let (mut records, types, handles) = held();
    records[2].depends = vec![10];

    assert!(is_miss(check_identities(&records, &types, &handles)));
}

#[test]
fn a_record_with_more_dependencies_than_its_recipe_expects_is_a_miss() {
    let (mut records, types, handles) = held();
    records[2].depends = vec![20, 10];

    assert!(is_miss(check_identities(&records, &types, &handles)));
}

#[test]
fn a_long_name_reserves_its_copy_and_its_payload() {
    // A bucket name of 1 MiB: the record holds one copy, and its payload a second.
    let name = 1 << 20;
    let bound = Copies::bytes(name).bound().unwrap();
    assert!(bound >= RECORD_ALLOWANCE + 2 * name as u64, "{bound}");
}

#[test]
fn byte_data_is_not_capped() {
    // A value body is counted exactly, so a body larger than the cap still has a bound.
    assert!(Copies::bytes(4 * RECORD_CAP).bound().is_ok());
}

#[test]
fn nested_values_over_the_cap_decline_and_reserve_a_node_for_each_byte_below_it() {
    let at_cap = vec![0u8; RECORD_CAP - 8];
    let bound = Copies::tree(&at_cap).unwrap().bound().unwrap();
    assert!(
        bound >= ((RECORD_CAP - 8) * TREE_NODE_BYTES) as u64,
        "{bound}"
    );
    let over = vec![0u8; RECORD_CAP + 1];
    assert!(Copies::tree(&over).unwrap().bound().is_err());
}

#[test]
fn a_debug_measure_counts_every_string_of_a_value() {
    let value = vec!["x".repeat(1000), "y".repeat(1000)];
    let copies = Copies::debug(&value);
    assert!(copies.bound().unwrap() >= (2000 * TREE_NODE_BYTES) as u64);
    assert!(
        Copies::debug(&vec!["z".repeat(RECORD_CAP)])
            .bound()
            .is_err()
    );
}

#[test]
fn a_node_of_a_measured_tree_fits_the_bytes_reserved_for_it() {
    use crate::services::rdbms::postgres::types::{DbColumnType, DbValue};
    // Each node takes at least one encoded byte or one character of its Debug text, and an
    // allocation of it adds at most 16 bytes of allocator overhead.
    for node in [size_of::<DbValue>(), size_of::<DbColumnType>()] {
        assert!(node + 16 <= TREE_NODE_BYTES, "a node of {node} bytes");
    }
}

#[test]
fn every_host_resource_type_has_exactly_one_recipe() {
    use crate::durable_host::*;
    let declared = [
        blobstore::recipe::host_resource_types(),
        cli::recipe::host_resource_types(),
        durability::recipe::host_resource_types(),
        external_durable_stream::recipe::host_resource_types(),
        golem::recipe::host_resource_types(),
        io::recipe::host_resource_types(),
        keyvalue::recipe::host_resource_types(),
        p3::http::recipe::host_resource_types(),
        p3::sockets::recipe::host_resource_types(),
        permissions::recipe::host_resource_types(),
        quota::recipe::host_resource_types(),
        rdbms::recipe::host_resource_types(),
        rdbms::postgres::recipe::host_resource_types(),
        rpc::recipe::host_resource_types(),
        schema_value_stream::host_resource_types(),
        secrets::recipe::host_resource_types(),
        sockets::recipe::host_resource_types(),
        tool::recipe::host_resource_types(),
        websocket::recipe::host_resource_types(),
        crate::wasi_filesystem::recipe::host_resource_types(),
    ]
    .concat();
    let recipes = super::recipes::<crate::workerctx::default::Context>();

    let mut problems = Vec::new();
    for (index, (ty, name)) in declared.iter().enumerate() {
        if declared[..index].iter().any(|(other, _)| other == ty) {
            problems.push(format!("{name} is declared twice"));
        }
        let count = recipes
            .iter()
            .filter(|recipe| recipe.resource_type() == *ty)
            .count();
        if count != 1 {
            problems.push(format!("{name} has {count} recipes"));
        }
    }
    for recipe in &recipes {
        if !declared.iter().any(|(ty, _)| *ty == recipe.resource_type()) {
            problems.push(format!(
                "the recipe {} is for a type that no module declares",
                recipe.name()
            ));
        }
    }
    let mut names: Vec<_> = recipes.iter().map(|recipe| recipe.name()).collect();
    names.sort_unstable();
    for pair in names.windows(2) {
        if pair[0] == pair[1] {
            problems.push(format!("two recipes are named {}", pair[0]));
        }
    }
    assert_eq!(problems, Vec::<String>::new());
}

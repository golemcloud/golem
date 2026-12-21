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

use super::dependency_order;
use crate::durable_host::runtime_image::codec::{HostResourceRecord, ImageMiss};
use test_r::test;

fn record(handle: u32, rep: u32, depends: &[u32]) -> HostResourceRecord {
    HostResourceRecord {
        instance: 0,
        handle,
        rep,
        recipe: "recipe".to_string(),
        payload: Vec::new(),
        depends: depends.to_vec(),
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

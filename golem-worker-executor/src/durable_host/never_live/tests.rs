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

use super::admits;
use golem_common::model::oplog::DurableFunctionType::{
    ReadLocal, ReadRemote, WriteLocal, WriteRemote,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use test_r::test;

/// A never-live owner admits a call that executes now only when it is `ReadLocal` and not
/// `Custom`: a write and a remote read are refused, and so is a `Custom` function that the guest
/// names after a local read.
#[test]
fn a_call_that_executes_now_is_admitted_only_when_it_is_a_local_read() {
    assert!(admits(
        true,
        true,
        &ReadLocal,
        &HostFunctionName::WallClockNow
    ));
    for function_type in [WriteLocal, ReadRemote, WriteRemote] {
        assert!(
            !admits(
                true,
                true,
                &function_type,
                &HostFunctionName::KeyvalueEventualGet
            ),
            "{function_type:?}"
        );
    }
    assert!(!admits(
        true,
        true,
        &ReadLocal,
        &HostFunctionName::Custom("wall_clock::now".to_string())
    ));
}

/// A never-live owner admits a call that only returns its recorded result, also a remote write
/// and a `Custom` function.
#[test]
fn a_recorded_result_is_admitted_for_every_call() {
    assert!(admits(
        true,
        false,
        &WriteRemote,
        &HostFunctionName::KeyvalueEventualGet
    ));
    assert!(admits(
        true,
        false,
        &WriteRemote,
        &HostFunctionName::Custom("x".to_string())
    ));
}

/// An unmarked owner admits every call, recorded or executing, so its snapshot hooks run as
/// before.
#[test]
fn an_unmarked_owner_admits_every_call() {
    for executes_now in [false, true] {
        assert!(admits(
            false,
            executes_now,
            &WriteRemote,
            &HostFunctionName::KeyvalueEventualGet
        ));
        assert!(admits(
            false,
            executes_now,
            &WriteRemote,
            &HostFunctionName::Custom("x".to_string())
        ));
    }
}

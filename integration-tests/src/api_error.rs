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

//! Checks of the typed errors that the generated REST clients return.

use golem_client::{Error, ErrorInfo};
use std::fmt::Debug;

/// Asserts that `result` is an error item of the generated client with the HTTP `status` and the
/// body code `code`, such as `error_code::AGENT_SECRET_NOT_FOUND`. An unexpected response with
/// the same status does not match.
#[track_caller]
pub fn assert_api_error<T: Debug, E: ErrorInfo + Debug>(
    result: &Result<T, Error<E>>,
    status: u16,
    code: &str,
) {
    match result {
        Err(Error::Item(error)) => {
            assert_eq!(error.status_code(), status, "unexpected status: {error:?}");
            assert_eq!(error.code(), Some(code), "unexpected code: {error:?}");
        }
        other => panic!("expected a {status} {code} error item, got {other:?}"),
    }
}

/// Asserts that `result` is an error item of the generated client with the HTTP `status`, and
/// does not check the body code. Use [`assert_api_error`] where the code is part of what the
/// test checks.
#[track_caller]
pub fn assert_api_status<T: Debug, E: ErrorInfo + Debug>(
    result: &Result<T, Error<E>>,
    status: u16,
) {
    match result {
        Err(Error::Item(error)) => {
            assert_eq!(error.status_code(), status, "unexpected status: {error:?}");
        }
        other => panic!("expected a {status} error item, got {other:?}"),
    }
}

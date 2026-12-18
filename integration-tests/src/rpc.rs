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

//! The outcome of a guest RPC call, as the RPC test components return it.

use golem_common::schema::FromSchema;

/// The `rpc-call-outcome` variant that the RPC test components return for a call.
#[derive(Debug, Clone, PartialEq, FromSchema)]
pub enum RpcCallOutcome {
    Ok,
    Denied { details: String },
    NotFound { details: String },
    ProtocolError { details: String },
    RemoteInternalError { details: String },
    ResourceExhausted { details: String },
    Conflict { details: String },
    Cancelled { details: String },
    CannotCancelRunning { details: String },
    ReentrantCall { details: String },
}

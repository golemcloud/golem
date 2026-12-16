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

//! Read-only queries over a public oplog, the settled-history check and the shape rules built on
//! them.

mod rules;
mod shape;
mod view;

pub use rules::{
    Boundary, CallRules, Calls, Count, Forbid, InvocationRules, Key, OplogRules, Terminals, Until,
};
pub use shape::OplogShape;
pub use view::{CallRecord, InvocationRecord, OplogView};

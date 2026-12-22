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

//! The recipes of custom durability resources.
//!
//! A live custom durable invocation and a saved custom invocation context hold the task context
//! of a running invocation. Replay rebuilds them only by replaying that invocation, and the
//! executor closes the open custom invocations of an invocation when it returns. There is no
//! reconstruction of them between invocations, so a held one declines the capture.

use super::{CustomInvocationContextSnapshot, LiveCustomDurableInvocation};
use crate::durable_host::runtime_image::recipes::{Declining, Recipe};
use crate::workerctx::WorkerCtx;
use std::marker::PhantomData;

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Declining::<LiveCustomDurableInvocation> {
        name: "golem:durability/live-custom-durable-invocation",
        reason: "a live custom durable invocation belongs to a running invocation",
        _type: PhantomData,
    }));
    recipes.push(Box::new(Declining::<CustomInvocationContextSnapshot> {
        name: "golem:durability/custom-invocation-context",
        reason: "a custom invocation context holds the task context of a running invocation",
        _type: PhantomData,
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    LiveCustomDurableInvocation,
    CustomInvocationContextSnapshot,
}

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

//! Recipes of the P2 and P3 terminals. A terminal holds no state, and replay gets it again from
//! the same `get-terminal-*` call, so a restore pushes a new one.

use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::runtime_image::recipes::{Recipe, Stateless};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::workerctx::WorkerCtx;
use wasmtime_wasi::p2::bindings::cli::{terminal_input, terminal_output};

pub(crate) fn add<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
    recipes.push(Box::new(Stateless::<Ctx, terminal_input::TerminalInput> {
        name: "wasi:cli@0.2/terminal-input",
        make: |ctx: &mut DurableWorkerCtx<Ctx>| {
            Ok(ctx.table().push_resource(terminal_input::TerminalInput)?)
        },
    }));
    recipes.push(Box::new(
        Stateless::<Ctx, terminal_output::TerminalOutput> {
            name: "wasi:cli@0.2/terminal-output",
            make: |ctx: &mut DurableWorkerCtx<Ctx>| {
                Ok(ctx.table().push_resource(terminal_output::TerminalOutput)?)
            },
        },
    ));
    recipes.push(Box::new(Stateless::<
        Ctx,
        wasmtime_wasi::p3::cli::TerminalInput,
    > {
        name: "wasi:cli@0.3/terminal-input",
        make: |ctx: &mut DurableWorkerCtx<Ctx>| {
            Ok(ctx
                .table()
                .push_resource(wasmtime_wasi::p3::cli::TerminalInput)?)
        },
    }));
    recipes.push(Box::new(Stateless::<
        Ctx,
        wasmtime_wasi::p3::cli::TerminalOutput,
    > {
        name: "wasi:cli@0.3/terminal-output",
        make: |ctx: &mut DurableWorkerCtx<Ctx>| {
            Ok(ctx
                .table()
                .push_resource(wasmtime_wasi::p3::cli::TerminalOutput)?)
        },
    }));
}

crate::durable_host::runtime_image::resources::host_resources! {
    terminal_input::TerminalInput,
    terminal_output::TerminalOutput,
    wasmtime_wasi::p3::cli::TerminalInput,
    wasmtime_wasi::p3::cli::TerminalOutput,
}

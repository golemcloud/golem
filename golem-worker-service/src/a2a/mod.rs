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

//! The A2A protocol surface of an agent type with an A2A handler (4.3). An A2A context is an
//! agent of the type, and a task is a top-level invocation of its handler method. The module
//! decodes both A2A bindings into operations on the worker service and encodes their answers;
//! the routes that serve it are mounted elsewhere.

pub mod bindings;
pub mod card;
pub mod denial;
pub mod operations;
pub mod projection;
pub mod state;

#[cfg(test)]
mod tests;

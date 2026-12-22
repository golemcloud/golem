// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::agentic::{
    AgentInvocationResult, BaseAgent, ExclusiveAgent, InvocationContext, SnapshotData,
};
use crate::golem_agentic::exports::golem::agent::guest::AgentType;
use crate::schema::wit::wire::{self, AgentError};
use std::cell::RefCell;

pub struct ResolvedAgent {
    pub agent: Box<dyn BaseAgent>,
}

impl ResolvedAgent {
    pub fn new(agent: Box<dyn BaseAgent>) -> ResolvedAgent {
        ResolvedAgent { agent }
    }

    /// Resolves an agent whose methods take `&mut self`. An invocation borrows the agent
    /// exclusively until it returns, so a second invocation that overlaps it panics; the
    /// executor never overlaps the invocations of a serial agent.
    pub fn exclusive(agent: impl ExclusiveAgent + 'static) -> ResolvedAgent {
        ResolvedAgent::new(Box::new(Exclusive(RefCell::new(agent))))
    }
}

struct Exclusive<T>(RefCell<T>);

#[async_trait::async_trait(?Send)]
impl<T: ExclusiveAgent> BaseAgent for Exclusive<T> {
    fn get_agent_id(&self) -> crate::AgentId {
        self.0.borrow().get_agent_id()
    }

    // https://github.com/golemcloud/golem/issues/2374#issuecomment-3618565370
    #[allow(clippy::await_holding_refcell_ref)]
    async fn invoke(
        &self,
        method_name: String,
        input: wire::SchemaValueTree,
        context: InvocationContext,
    ) -> Result<AgentInvocationResult, AgentError> {
        self.0
            .borrow_mut()
            .invoke(method_name, input, context)
            .await
    }

    fn get_definition(&self) -> AgentType {
        self.0.borrow().get_definition()
    }

    #[allow(clippy::await_holding_refcell_ref)]
    async fn save_snapshot_base(&self) -> Result<SnapshotData, String> {
        self.0.borrow().save_snapshot_base().await
    }
}

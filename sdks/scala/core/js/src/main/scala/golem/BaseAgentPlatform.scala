/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package golem

import golem.wasi.Environment

/**
 * Reads the running agent's identity from the environment variables that Golem
 * sets. The agent reads them only when its permission card allows
 * `env(?agent) @ ?agent : read : GOLEM_AGENT_ID` and `GOLEM_AGENT_TYPE`.
 */
private[golem] object BaseAgentPlatform {
  def agentId: AgentId = {
    val text = Environment
      .getEnvironment()
      .getOrElse(
        "GOLEM_AGENT_ID",
        throw new IllegalStateException(
          "GOLEM_AGENT_ID is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_ID"
        )
      )
    AgentId.parse(text).fold(error => throw new IllegalStateException(error), identity)
  }

  def agentType: String =
    Environment.getEnvironment().getOrElse("GOLEM_AGENT_TYPE", "")
}

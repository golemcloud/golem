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

package golem.bridge.runtime

export golem.bridge.runtime.{
  AgentId as ActorId,
  AgentBinary as ActorBinary,
  AgentStream as ActorStream,
  AgentStreamStep as ActorStreamStep,
  AgentStreamTerminal as ActorStreamTerminal,
  AgentStreamError as ActorStreamError,
  AgentStreamEnded as ActorStreamEnded,
  AgentConfigEntry as ActorConfigEntry,
  CreateAgentRequest as CreateActorRequest,
  AgentReference as ActorReference,
  AgentInvocationRequest as ActorInvocationRequest,
  AgentInvocationResult as ActorInvocationResult,
  ResolvedAgent as ResolvedActor
}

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

package object golem extends GolemPackageBase {

  /** Register `@agentImplementation` implementations (Scala.js). */
  val AgentImplementation: runtime.autowire.AgentImplementation.type =
    runtime.autowire.AgentImplementation

  type AgentDefinition[Trait] = runtime.autowire.AgentDefinition[Trait]
  type AgentMode              = runtime.autowire.AgentMode
  val AgentMode: runtime.autowire.AgentMode.type = runtime.autowire.AgentMode

  val ActorImplementation: runtime.autowire.AgentImplementation.type = AgentImplementation
  type ActorDefinition[Trait] = AgentDefinition[Trait]
  type ActorMode              = AgentMode
  val ActorMode: runtime.autowire.AgentMode.type = AgentMode

}

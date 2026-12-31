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

private[golem] trait GolemPackageBase {
  // ---------------------------------------------------------------------------
  // Annotations (commonly used on agent traits / methods)
  // ---------------------------------------------------------------------------
  type agentDefinition             = runtime.annotations.agentDefinition
  type agentImplementation         = runtime.annotations.agentImplementation
  type actorDefinition             = runtime.annotations.agentDefinition
  type actorImplementation         = runtime.annotations.agentImplementation
  type functionDefinition          = runtime.annotations.toolDefinition
  type functionImplementation      = runtime.annotations.toolImplementation
  type functionMiddleware          = runtime.annotations.toolMiddleware
  type universalFunctionMiddleware = runtime.annotations.universalToolMiddleware
  type description                 = runtime.annotations.description
  type prompt                      = runtime.annotations.prompt
  type endpoint                    = runtime.annotations.endpoint
  type header                      = runtime.annotations.header

  type DurabilityMode = runtime.annotations.DurabilityMode
  val DurabilityMode: runtime.annotations.DurabilityMode.type = runtime.annotations.DurabilityMode
}

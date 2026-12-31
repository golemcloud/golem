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

package golem.runtime.annotations

import java.lang.annotation.{ElementType, Retention, RetentionPolicy, Target}
import scala.annotation.StaticAnnotation

/**
 * Marks an agent trait with a Golem agent type name.
 *
 * Companion ergonomics are provided by `golem.AgentCompanion`.
 */
@Retention(RetentionPolicy.RUNTIME)
@Target(Array(ElementType.TYPE))
final class agentDefinition(
  val typeName: String = "",
  val mode: DurabilityMode = DurabilityMode.Durable,
  val mount: String = "",
  val auth: Boolean = false,
  val cors: Array[String] = Array.empty,
  val phantomAgent: Boolean = false,
  val webhookSuffix: String = "",
  val snapshotting: String = "disabled",
  val exposeFiles: Array[(String, String)] = Array.empty,
  val fileResponseHeaders: Array[(String, String)] = Array.empty,
  val agentIdPath: String = "",
  val agentIdQuery: String = "",
  val createRoute: String = "",
  val a2a: A2a = null,
  val phantomActor: Boolean = false,
  val serial: Boolean = false,
  val idleAdmissionPause: String = ""
) extends StaticAnnotation

/**
 * Declares a method of the agent as its A2A handler, in
 * `@agentDefinition(a2a = A2a(handler = "onMessage", ...))`.
 *
 * The handler takes one [[golem.schema.Multimodal]] parameter and returns a
 * multimodal value, an `AgentStream` of them or an `AgentStream` of
 * [[golem.schema.TaskUpdate]], optionally inside `Either[E, _]`. The host
 * checks the output when the component is deployed. `accepts` and `produces`
 * are the media types the Agent Card advertises by default.
 */
final class A2a(
  val handler: String,
  val accepts: Array[String] = Array.empty,
  val produces: Array[String] = Array.empty,
  val skills: Array[A2aSkill] = Array.empty
)

/** A skill that the Agent Card of an A2A handler lists. */
final class A2aSkill(
  val id: String,
  val name: String,
  val description: String = "",
  val tags: Array[String] = Array.empty,
  val examples: Array[String] = Array.empty
)

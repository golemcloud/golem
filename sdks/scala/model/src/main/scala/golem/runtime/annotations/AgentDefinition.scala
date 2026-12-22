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
  val phantomIdPath: String = "",
  val phantomIdQuery: String = "",
  val phantomIdOptional: Boolean = false,
  val phantomActor: Boolean = false
) extends StaticAnnotation

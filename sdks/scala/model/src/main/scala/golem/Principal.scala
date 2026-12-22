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

import zio.blocks.schema.Schema

import java.util.UUID

sealed trait Principal extends Product with Serializable

object Principal {
  type Actor = Agent
  val Actor: Agent.type = Agent

  final case class Oidc(
    sub: String,
    issuer: String,
    claims: String,
    email: Option[String] = None,
    name: Option[String] = None,
    emailVerified: Option[Boolean] = None,
    givenName: Option[String] = None,
    familyName: Option[String] = None,
    picture: Option[String] = None,
    preferredUsername: Option[String] = None
  ) extends Principal

  final case class Agent(
    componentId: UUID,
    agentId: String
  ) extends Principal

  final case class GolemUser(
    accountId: UUID
  ) extends Principal

  case object Anonymous extends Principal

  implicit val schema: Schema[Principal] = Schema.derived
}

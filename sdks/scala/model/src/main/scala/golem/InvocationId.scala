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

import java.util.UUID

/**
 * Identifies one invocation by its agent or tool owner and UUID.
 *
 * The text form is `<agent-id>.<uuid>` or `tool:<tool-name>.<uuid>`. UUIDs
 * accept hexadecimal digits in either case and normalize them to lower case.
 */
final case class InvocationId(owner: InvocationId.Owner, uuid: UUID) {
  override def toString: String = s"$owner.$uuid"
}

object InvocationId {
  sealed trait Owner extends Product with Serializable
  object Owner {
    final case class Agent(agentId: AgentId) extends Owner {
      override def toString: String = agentId.toString
    }
    final case class Tool(toolName: String) extends Owner {
      require(golem.tool.ToolValidation.isValidIdentifier(toolName), s"Invalid tool name: $toolName")
      override def toString: String = s"tool:$toolName"
    }
  }

  private val UuidLength = 36

  def parse(text: String): Either[String, InvocationId] = {
    val separator = text.length - UuidLength - 1
    val invalid   = s"Invalid invocation ID, expected <agent-id>.<uuid> or tool:<tool-name>.<uuid>: $text"
    if (separator <= 0 || text.charAt(separator) != '.')
      Left(invalid)
    else
      for {
        owner <- {
          val prefix = text.substring(0, separator)
          if (prefix.startsWith("tool:")) {
            val name = prefix.substring("tool:".length)
            if (golem.tool.ToolValidation.isValidIdentifier(name)) Right(Owner.Tool(name): Owner)
            else Left(invalid)
          } else AgentId.parse(prefix).map(Owner.Agent(_): Owner).left.map(_ => invalid)
        }
        uuid <- CanonicalUuid
                  .parse(asciiLowerCase(text.substring(separator + 1)))
                  .left
                  .map(_ => invalid)
      } yield InvocationId(owner, uuid)
  }

  private def asciiLowerCase(text: String): String =
    text.map(c => if (c >= 'A' && c <= 'Z') (c + ('a' - 'A')).toChar else c)
}

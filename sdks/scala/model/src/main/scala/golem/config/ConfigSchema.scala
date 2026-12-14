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

package golem.config

import golem.reflection.SchemaRef
import golem.schema.{DiscriminatorRule, MetadataEnvelope, SchemaGraph, SchemaType, SchemaTypeBody, SchemaValue}
import scala.collection.immutable.ListMap
import zio.blocks.schema.Schema
import zio.blocks.schema.json.Json

trait ConfigSchema[T] {
  def describe(path: List[String]): List[AgentConfigDeclaration]
}

object ConfigSchema {

  /**
   * Schema modifier key for a canonical JSON default on a static config field.
   */
  final val DefaultKey = "golem.config.default"

  private[golem] def canonicalName(name: String): String = {
    require(name.matches("[A-Za-z_-][A-Za-z0-9_-]*"), s"Invalid config field $name")
    val words = name
      .replaceAll("([a-z][0-9]*)([A-Z])", "$1_$2")
      .replaceAll("([A-Z0-9])([A-Z][a-z])", "$1_$2")
      .split("[_-]+")
      .filter(_.nonEmpty)
      .map(_.toLowerCase(java.util.Locale.ROOT))
    require(words.nonEmpty, s"Invalid config field $name")
    words.head + words.tail.map(word => word.head.toUpper + word.tail).mkString
  }

  /**
   * Project config names without changing the positional codec or ordinary
   * method schemas.
   */
  private[golem] def canonicalGraph(graph: SchemaGraph): SchemaGraph = {
    import SchemaTypeBody.*
    def visit(node: SchemaType, namespace: Boolean, targetGraph: Option[SchemaGraph] = None): SchemaType = {
      def child(value: SchemaType): SchemaType                                                           = visit(value, namespace, targetGraph)
      def metadata(original: MetadataEnvelope, source: SchemaType, target: SchemaType): MetadataEnvelope =
        targetGraph.fold(original) { projected =>
          original.copy(examples = original.examples.map { text =>
            val result = for {
              json  <- Json.parse(text).left.map(_.toString)
              value <- SchemaRef(graph, source).validateJson(json).left.map(_.map(_.message).mkString("; "))
              json  <- SchemaRef(projected, target).unpackJson(value).left.map(_.message)
              _     <- SchemaRef(projected, target).validateJson(json).left.map(_.map(_.message).mkString("; "))
            } yield json.toString
            result.fold(error => throw new IllegalArgumentException(s"Invalid config example: $error"), identity)
          })
        }
      val body = node.body match {
        case RefType(id)        => RefType(if (namespace) s"$id/config" else id)
        case RecordType(fields) =>
          val names = fields.map(field => canonicalName(field.name))
          require(names.distinct.size == names.size, "Duplicate canonical config fields")
          RecordType(fields.zip(names).map { case (field, name) =>
            val body = child(field.body)
            field.copy(name = name, body = body, metadata = metadata(field.metadata, field.body, body))
          })
        case EnumType(cases) =>
          val names = cases.map(canonicalName)
          require(names.distinct.size == names.size, "Duplicate canonical config cases")
          EnumType(names)
        case VariantType(cases) =>
          val names = cases.map(c => canonicalName(c.name))
          require(names.distinct.size == names.size, "Duplicate canonical config cases")
          VariantType(cases.zip(names).map { case (c, name) =>
            val payload = c.payload.map(child)
            c.copy(
              name = name,
              payload = payload,
              metadata = c.payload.zip(payload).fold(c.metadata) { case (source, target) =>
                metadata(c.metadata, source, target)
              }
            )
          })
        case UnionType(branches) =>
          UnionType(branches.map { branch =>
            val discriminator = branch.discriminator match {
              case DiscriminatorRule.FieldEquals(field) =>
                DiscriminatorRule.FieldEquals(field.copy(fieldName = canonicalName(field.fieldName)))
              case DiscriminatorRule.FieldAbsent(name) => DiscriminatorRule.FieldAbsent(canonicalName(name))
              case other                               => other
            }
            val body = child(branch.body)
            branch.copy(
              body = body,
              discriminator = discriminator,
              metadata = metadata(branch.metadata, branch.body, body)
            )
          })
        case TupleType(elements)            => TupleType(elements.map(child))
        case ListType(element)              => ListType(child(element))
        case FixedListType(element, length) => FixedListType(child(element), length)
        case MapType(key, value)            => MapType(child(key), child(value))
        case OptionType(element)            => OptionType(child(element))
        case ResultType(ok, err)            => ResultType(ok.map(child), err.map(child))
        case SecretType(spec)               => SecretType(spec.copy(inner = child(spec.inner)))
        case FutureType(element)            => FutureType(element.map(child))
        case StreamType(element)            => StreamType(element.map(child))
        case other                          => other
      }
      val target = node.copy(body = body)
      target.copy(metadata = metadata(node.metadata, node, target))
    }
    val projected = SchemaGraph(
      ListMap.from(graph.defs.map { case (id, definition) =>
        id -> definition.copy(body = visit(definition.body, false))
      }),
      visit(graph.root, false)
    )
    val namespace = projected != graph
    val shapes    =
      if (!namespace) graph
      else
        SchemaGraph(
          ListMap.from(graph.defs.map { case (id, definition) =>
            s"$id/config" -> definition.copy(body = visit(definition.body, true))
          }),
          visit(graph.root, true)
        )
    SchemaGraph(
      ListMap.from(graph.defs.map { case (id, definition) =>
        (if (namespace) s"$id/config" else id) -> definition.copy(body =
          visit(definition.body, namespace, Some(shapes))
        )
      }),
      visit(graph.root, namespace, Some(shapes))
    )
  }

  private[golem] def defaultValue(graph: SchemaGraph, json: String): SchemaValue = {
    val ref    = SchemaRef(graph)
    val result = for {
      parsed <- Json.parse(json).left.map(_.toString)
      value  <- ref.validateJson(parsed).left.map(_.map(_.message).mkString("; "))
    } yield value
    result.fold(error => throw new IllegalArgumentException(s"Invalid config default: $error"), identity)
  }

  def apply[T](implicit cs: ConfigSchema[T]): ConfigSchema[T] = cs

  implicit inline def fromSchema[A](implicit schema: Schema[A]): ConfigSchema[A] = {
    val mapped = ConfigIntrospection.mappedWrappers[A]
    new ConfigSchema[A] {
      def describe(path: List[String]): List[AgentConfigDeclaration] = {
        ConfigIntrospection.checkWrappers(schema.reflect, path, mapped)
        ConfigIntrospection.declarations[A](path)
      }
    }
  }
}

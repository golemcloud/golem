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

package golem.schema.validation

import golem.schema._
import golem.schema.SchemaTypeBody._

/**
 * Checks that a type with the `standard-multimodal` or `task-update` role has
 * that role's shape, as defined by [[StandardShapes]]. Case and field names,
 * their order, and payload structure must match; metadata other than the role
 * and the restrictions of `binary` and `url` are not compared.
 */
private[golem] object RoleShape {

  /** The first difference, or `None` for a match or any other role. */
  def check(graph: SchemaGraph, tpe: SchemaType): Option[String] = {
    val expected = tpe.metadata.role match {
      case Some(Role.StandardMultimodal) => StandardShapes.multimodalType
      case Some(Role.TaskUpdate)         => StandardShapes.taskUpdateType
      case _                             => return None
    }
    compare(graph, expected, tpe, Nil).left.toOption
  }

  private def compare(
    graph: SchemaGraph,
    expected: SchemaType,
    actual: SchemaType,
    path: List[String]
  ): Either[String, Unit] = {
    def at = if (path.isEmpty) "the root" else path.reverse.mkString("`", ".", "`")
    RefResolution.resolveRef(graph, actual).left.map(_.message).flatMap { resolved =>
      val actualRole = actual.metadata.role.orElse(resolved.metadata.role)
      // The root carries the role being checked, so only nested roles are compared.
      if (path.nonEmpty && expected.metadata.role != actualRole)
        Left(s"$at must have role ${roleName(expected.metadata.role)}, found ${roleName(actualRole)}")
      else compareBody(graph, expected.body, resolved.body, path, at)
    }
  }

  private def compareBody(
    graph: SchemaGraph,
    expected: SchemaTypeBody,
    actual: SchemaTypeBody,
    path: List[String],
    at: => String
  ): Either[String, Unit] = (expected, actual) match {
    case (RecordType(e), RecordType(a)) =>
      val (eNames, aNames) = (e.map(_.name), a.map(_.name))
      if (eNames != aNames) Left(s"$at must have the fields ${names(eNames)}, found ${names(aNames)}")
      else all(e.zip(a))((ef, af) => compare(graph, ef.body, af.body, ef.name :: path))
    case (VariantType(e), VariantType(a)) =>
      val (eNames, aNames) = (e.map(_.name), a.map(_.name))
      if (eNames != aNames) Left(s"$at must have the cases ${names(eNames)}, found ${names(aNames)}")
      else
        all(e.zip(a)) { (ec, ac) =>
          (ec.payload, ac.payload) match {
            case (Some(ep), Some(ap)) => compare(graph, ep, ap, ec.name :: path)
            case (None, None)         => Right(())
            case _                    => Left(s"`${(ec.name :: path).reverse.mkString(".")}` has a different payload")
          }
        }
    case (ListType(e), ListType(a))         => compare(graph, e, a, path)
    case (OptionType(e), OptionType(a))     => compare(graph, e, a, path)
    case (MapType(ek, ev), MapType(ak, av)) =>
      compare(graph, ek, ak, path).flatMap(_ => compare(graph, ev, av, path))
    case (StringType, StringType) | (BoolType, BoolType) | (JsonType, JsonType) | (BinaryType(_), BinaryType(_)) |
        (UrlType(_), UrlType(_)) =>
      Right(())
    case _ => Left(s"$at must be ${kindName(expected)}, found ${kindName(actual)}")
  }

  private def all[A](pairs: List[(A, A)])(check: (A, A) => Either[String, Unit]): Either[String, Unit] =
    pairs.foldLeft[Either[String, Unit]](Right(())) { case (result, (e, a)) => result.flatMap(_ => check(e, a)) }

  private def names(values: List[String]): String = values.mkString("[", ", ", "]")

  private def roleName(role: Option[Role]): String = role match {
    case None                          => "none"
    case Some(Role.StandardMultimodal) => "standard-multimodal"
    case Some(Role.TaskUpdate)         => "task-update"
    case Some(other)                   => other.toString
  }

  private def kindName(body: SchemaTypeBody): String = body match {
    case _: RecordType  => "a record"
    case _: VariantType => "a variant"
    case _: ListType    => "a list"
    case _: OptionType  => "an option"
    case _: MapType     => "a map"
    case StringType     => "a string"
    case BoolType       => "a bool"
    case JsonType       => "json"
    case _: BinaryType  => "binary"
    case _: UrlType     => "a url"
    case _              => "another type"
  }
}

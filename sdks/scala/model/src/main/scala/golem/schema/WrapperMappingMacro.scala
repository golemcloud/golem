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

package golem.schema

import scala.quoted.*

private[golem] object WrapperMappingMacro {
  def representation(using Quotes)(tpe: quotes.reflect.TypeRepr): Option[quotes.reflect.TypeRepr] = {
    import quotes.reflect.*

    def find(ty: TypeRepr, seen: Set[String]): Option[TypeRepr] = ty.dealias.asType match {
      case '[a] =>
        Implicits.search(TypeRepr.of[WrapperMapping[a, ?]]) match {
          case found: ImplicitSearchSuccess =>
            if (seen(ty.show)) report.errorAndAbort(s"Cyclic WrapperMapping for ${ty.show}")
            val mapping   = found.tree
            val companion = ty.typeSymbol.companionModule
            if (
              companion == Symbol.noSymbol || mapping.symbol.owner != companion.moduleClass ||
              !mapping.symbol.flags.is(Flags.Given) || mapping.symbol.paramSymss.exists(_.exists(_.isType))
            )
              report.errorAndAbort(
                s"Declare WrapperMapping[${ty.show}, Representation] as a non-generic explicitly typed given in the wrapper companion"
              )
            val repr = mapping.tpe.widen.dealias
              .baseType(Symbol.requiredClass("golem.schema.WrapperMapping"))
              .typeArgs(1)
              .dealias
            repr match {
              case TypeBounds(_, _) =>
                report.errorAndAbort(s"WrapperMapping for ${ty.show} requires a concrete representation type")
              case _ if repr.typeSymbol.flags.is(Flags.Param) =>
                report.errorAndAbort(s"WrapperMapping for ${ty.show} requires a concrete representation type")
              case _ => ()
            }
            find(repr, seen + ty.show)
            Some(repr)
          case failure: AmbiguousImplicits =>
            report.errorAndAbort(s"Ambiguous WrapperMapping for ${ty.show}: ${failure.explanation}")
          case _ =>
            if (
              ty <:< TypeRepr.of[Tuple] || Set(
                "scala.Option",
                "scala.util.Either",
                "scala.Array",
                "scala.collection.immutable.List",
                "scala.collection.immutable.Vector",
                "scala.collection.immutable.Set",
                "scala.collection.immutable.Seq",
                "scala.collection.immutable.Map"
              )(ty.typeSymbol.fullName)
            )
              ty.typeArgs.foreach(arg => find(arg.dealias, seen))
            None
        }
    }

    find(tpe, Set.empty)
  }
}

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

package golem.runtime.macros

import golem.runtime.{InputRecordCodec, OutputCodec, ParamCodec}
import golem.schema.{FromSchema, IntoSchema}
import golem.schema.wire.ConcreteCodec

import scala.quoted.*

private[macros] object AgentCodecExprs {
  private val schemaHint: String =
    "\nHint: IntoSchema/FromSchema are derived from zio.blocks.schema.Schema.\n" +
      "Define or import an implicit Schema[T] for your type.\n" +
      "Use `final case class T(...) derives zio.blocks.schema.Schema` (or `given Schema[T] = Schema.derived`).\n"

  def summonInto[A: Type](position: String)(using Quotes): Expr[IntoSchema[A]] =
    Expr.summon[IntoSchema[A]].getOrElse {
      import quotes.reflect.*
      report.errorAndAbort(s"Unable to summon IntoSchema for $position with type ${Type.show[A]}.$schemaHint")
    }

  def summonFrom[A: Type](position: String)(using Quotes): Expr[FromSchema[A]] =
    Expr.summon[FromSchema[A]].getOrElse {
      import quotes.reflect.*
      report.errorAndAbort(s"Unable to summon FromSchema for $position with type ${Type.show[A]}.$schemaHint")
    }

  /**
   * Build the `InputRecordCodec[In]` for a constructor/method input from its
   * user-supplied parameters: `unit` (no args), `single` (one arg), or
   * `fromParams` (multiple args, encoded positionally as `Vector[Any]`).
   */
  def inputCodecExpr[In: Type](using
    Quotes
  )(
    access: MethodParamAccess,
    context: String,
    params: List[(String, quotes.reflect.TypeRepr)]
  ): Expr[InputRecordCodec[In]] = {
    import quotes.reflect.*
    access match {
      case MethodParamAccess.NoArgs =>
        '{ InputRecordCodec.unit }.asExprOf[InputRecordCodec[In]]
      case MethodParamAccess.SingleArg =>
        val (name, tpe) = params.head
        tpe.asType match {
          case '[a] =>
            val into = summonInto[a](s"input of $context")
            val from = summonFrom[a](s"input of $context")
            '{ InputRecordCodec.single[a](${ Expr(name) })($into, $from) }.asExprOf[InputRecordCodec[In]]
        }
      case MethodParamAccess.MultiArgs =>
        val paramCodecs = paramCodecsExpr(context, params)
        '{ InputRecordCodec.fromParams($paramCodecs) }.asExprOf[InputRecordCodec[In]]
    }
  }

  private def paramCodecsExpr(using
    Quotes
  )(
    context: String,
    params: List[(String, quotes.reflect.TypeRepr)]
  ): Expr[List[ParamCodec]] = {
    val entries = params.map { case (name, tpe) =>
      tpe.asType match {
        case '[p] =>
          val into = summonInto[p](s"parameter '$name' of $context")
          val from = summonFrom[p](s"parameter '$name' of $context")
          '{
            ParamCodec(
              ${ Expr(name) },
              $into.asInstanceOf[IntoSchema[Any]],
              $from.asInstanceOf[FromSchema[Any]]
            )
          }
      }
    }
    Expr.ofList(entries)
  }

  /**
   * Build the `OutputCodec[Out]` for a method's return type: `unit` for `Unit`
   * (the host returns `none`), otherwise `single` carrying the value codec.
   */
  def outputCodecExpr[Out: Type](using Quotes)(context: String): Expr[OutputCodec[Out]] = {
    import quotes.reflect.*
    if (TypeRepr.of[Out] =:= TypeRepr.of[Unit]) '{ OutputCodec.unit[Out] }
    else {
      val into = summonInto[Out](s"output of $context")
      val from = summonFrom[Out](s"output of $context")
      '{ OutputCodec.single[Out]($into, $from) }
    }
  }

  enum MethodParamAccess {
    case NoArgs
    case SingleArg
    case MultiArgs
  }

  def inputShape(using
    Quotes
  )(
    params: List[(String, quotes.reflect.TypeRepr)]
  ): (MethodParamAccess, quotes.reflect.TypeRepr) = {
    import quotes.reflect.*
    params match {
      case Nil             => MethodParamAccess.NoArgs    -> TypeRepr.of[Unit]
      case (_, tpe) :: Nil => MethodParamAccess.SingleArg -> tpe
      case _               => MethodParamAccess.MultiArgs -> TypeRepr.of[Vector[Any]]
    }
  }

  def wireInputCodecExpr[In: Type](using
    Quotes
  )(
    access: MethodParamAccess,
    params: List[(String, quotes.reflect.TypeRepr)]
  ): Expr[ConcreteCodec[In]] = {
    val fields = Expr.ofList(params.map { case (name, tpe) =>
      tpe.asType match {
        case '[a] => '{ (${ Expr(name) }, ConcreteCodec.derived[a].asInstanceOf[ConcreteCodec[Any]]) }
      }
    })
    val record = '{ ConcreteCodec.record($fields.toVector) }
    access match {
      case MethodParamAccess.NoArgs    => '{ $record.xmap[In](_ => ().asInstanceOf[In], _ => Vector.empty) }
      case MethodParamAccess.SingleArg => '{ $record.xmap[In](_.head.asInstanceOf[In], value => Vector(value)) }
      case MethodParamAccess.MultiArgs => record.asExprOf[ConcreteCodec[In]]
    }
  }

  def wireOutputCodecExpr[Out: Type](using Quotes): Expr[Option[ConcreteCodec[Out]]] = {
    import quotes.reflect.*
    if (TypeRepr.of[Out] =:= TypeRepr.of[Unit]) '{ None } else '{ Some(ConcreteCodec.derived[Out]) }
  }
}

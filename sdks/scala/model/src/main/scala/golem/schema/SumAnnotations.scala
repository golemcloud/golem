package golem.schema

import zio.blocks.schema.Modifier
import scala.quoted.*

private[golem] object SumAnnotations {
  def fromSymbol(using q: Quotes)(symbol: q.reflect.Symbol): List[Modifier] = {
    import q.reflect.*
    symbol.annotations.flatMap { annotation =>
      val name = annotation.tpe.typeSymbol.fullName
      val args = annotation match {
        case Apply(_, args) => args.map { case NamedArg(_, value) => value; case value => value }
        case _              => Nil
      }
      def string(index: Int): String = args.lift(index) match {
        case Some(Literal(StringConstant(value))) => value
        case _                                    => report.errorAndAbort(s"$name requires literal string arguments")
      }
      name match {
        case "golem.runtime.annotations.unwrappedPayload" =>
          Some(Modifier.config("golem.unwrapped-payload", "true"))
        case "golem.runtime.annotations.schemaKind" =>
          Some(Modifier.config("golem.sum-kind", string(0)))
        case "golem.runtime.annotations.unionCase" =>
          val literal = args.lift(2) match {
            case Some(Literal(StringConstant(value))) => "\u0000" + value
            case _                                    => ""
          }
          Some(Modifier.config("golem.union." + string(0), string(1) + literal))
        case _ => None
      }
    }
  }

  def kind(modifiers: Seq[Modifier], allUnit: Boolean): String = {
    val choices = modifiers.collect { case Modifier.config("golem.sum-kind", value) => value }
    require(choices.size <= 1, "A sum must have at most one schemaKind")
    val result = choices.headOption.getOrElse(if (allUnit) "enum" else "variant")
    require(Set("enum", "variant", "union")(result), s"Unknown sum kind '$result'")
    require(result != "enum" || allUnit, "An explicit Enum cannot have payloads")
    result
  }

  def unwrapped(modifiers: Seq[Modifier], fieldCount: Int): Boolean = {
    val selected = modifiers.exists { case Modifier.config("golem.unwrapped-payload", "true") => true; case _ => false }
    require(!selected || fieldCount == 1, "@unwrappedPayload requires exactly one constructor field")
    selected
  }

  def rule(modifiers: Seq[Modifier]): DiscriminatorRule = {
    val rules = modifiers.collect {
      case Modifier.config(key, value) if key.startsWith("golem.union.") =>
        val parts = value.split("\u0000", -1)
        key.stripPrefix("golem.union.") match {
          case "prefix"      => DiscriminatorRule.Prefix(value)
          case "suffix"      => DiscriminatorRule.Suffix(value)
          case "contains"    => DiscriminatorRule.Contains(value)
          case "regex"       => DiscriminatorRule.Regex(value)
          case "fieldEquals" => DiscriminatorRule.FieldEquals(FieldDiscriminator(parts(0), parts.lift(1)))
          case "fieldAbsent" => DiscriminatorRule.FieldAbsent(value)
          case other         => throw SchemaEncodeError(s"Unknown Union discriminator '$other'")
        }
    }
    require(rules.size == 1, "Each Union case requires exactly one @unionCase rule")
    rules.head
  }
}

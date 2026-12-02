package golem.runtime.annotations

import zio.blocks.schema.Modifier

/**
 * Use the sole constructor field as the case payload, regardless of its name.
 */
final class unwrappedPayload extends Modifier.config("golem.unwrapped-payload", "true")

/** Pin a sum to `enum`, `variant`, or `union` instead of inferring its kind. */
final class schemaKind(kind: String) extends Modifier.config("golem.sum-kind", kind)

/** Select a Union branch by a rule on its complete canonical body. */
final class unionCase(rule: String, value: String, literal: String = null)
    extends Modifier.config("golem.union." + rule, value + (if (literal == null) "" else "\u0000" + literal))

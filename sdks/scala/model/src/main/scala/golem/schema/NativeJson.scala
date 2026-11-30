/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at http://license.golem.cloud/LICENSE
 */

package golem.schema

import zio.blocks.schema.json.Json

/**
 * Acceptance policy for a JSON leaf, independent of its schema/wire envelope.
 */
private[golem] object NativeJson {
  private val MaxDepth   = 127
  private val DepthError = s"JSON nesting exceeds maximum depth of $MaxDepth"

  def parse(text: String): Either[String, Json] = {
    var depth    = 0
    var inString = false
    var escaped  = false
    var index    = 0
    while (index < text.length) {
      val c = text.charAt(index)
      if (inString) {
        if (escaped) escaped = false
        else if (c == '\\') escaped = true
        else if (c == '"') inString = false
      } else
        c match {
          case '"'       => inString = true
          case '[' | '{' =>
            depth += 1
            if (depth > MaxDepth) return Left(DepthError)
          case ']' | '}' => depth = math.max(0, depth - 1)
          case _         => ()
        }
      index += 1
    }
    Json.parse(text).left.map(_.toString)
  }

  def encode(value: Json): Either[String, String] = {
    def valid(value: Json, depth: Int): Boolean = value match {
      case Json.Array(values)  => depth < MaxDepth && values.forall(valid(_, depth + 1))
      case Json.Object(fields) => depth < MaxDepth && fields.forall(field => valid(field._2, depth + 1))
      case _                   => true
    }
    if (valid(value, 0)) Right(Json.jsonCodec.encodeToString(value))
    else Left(DepthError)
  }
}

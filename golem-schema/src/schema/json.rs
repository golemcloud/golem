// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://license.golem.cloud/LICENSE

//! Native JSON acceptance. Raw schema and wire carriers remain unvalidated text.

use super::canonical::ParseError;
use serde_json::Value;

/// Maximum number of nested arrays and objects in one JSON leaf.
/// This matches the existing serde_json parser's recursion ceiling.
pub const MAX_JSON_DEPTH: usize = 127;

const DEPTH_ERROR: &str = "JSON nesting exceeds maximum depth of 127";

/// Parse native JSON with an explicit, runtime-independent nesting limit.
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > MAX_JSON_DEPTH {
                        return Err(ParseError::OutOfRange(DEPTH_ERROR));
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    serde_json::from_str(text).map_err(|e| ParseError::BadFormat(e.to_string()))
}

/// Check a native value before recursively serializing it.
pub fn validate_depth(value: &Value) -> Result<(), ParseError> {
    fn visit(value: &Value, depth: usize) -> Result<(), ParseError> {
        match value {
            Value::Array(values) => {
                if depth == MAX_JSON_DEPTH {
                    return Err(ParseError::OutOfRange(DEPTH_ERROR));
                }
                for value in values {
                    visit(value, depth + 1)?;
                }
            }
            Value::Object(values) => {
                if depth == MAX_JSON_DEPTH {
                    return Err(ParseError::OutOfRange(DEPTH_ERROR));
                }
                for value in values.values() {
                    visit(value, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    visit(value, 0)
}

// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{
    ClassPermissionPattern, PermissionClass, PermissionPattern, PolymorphicClassPermissionPattern,
    PolymorphicPermissionPattern, ResourcePattern, VerbPattern,
};
use crate::base_model::card::parsing::CardParseError;
use crate::model::card::owner::ToolOwnerPattern;
use serde::{Deserialize, Serialize};

mod canonical;
pub use canonical::*;
mod value;
pub use value::{ToolGlobToken, ToolPatternError};
mod normalization;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ToolResourcePattern {
    AnyInvocation,
    Invocation(CanonicalToolPattern),
    Request(ToolInvocation),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct ToolInvocationPattern {
    pub command_path: Option<Vec<ToolIdentifier>>,
    pub args: Vec<ToolArgPattern>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct ToolIdentifier(pub String);

impl ToolIdentifier {
    pub fn parse(value: &str) -> Result<Self, String> {
        let mut chars = value.chars();
        if chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            Ok(Self(value.to_string()))
        } else {
            Err(value.to_string())
        }
    }
}

impl ToolInvocationPattern {
    pub fn from_command_and_args(command_path: &[&str], args: &[&str]) -> Result<Self, String> {
        let command_path = if command_path.is_empty() {
            None
        } else {
            Some(
                command_path
                    .iter()
                    .map(|segment| ToolIdentifier::parse(segment))
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };
        let args = args
            .iter()
            .map(|arg| {
                if let Some(long) = arg.strip_prefix("--") {
                    let (name, value) = match long.split_once('=') {
                        Some((name, value)) => (
                            name,
                            Some(ToolValuePattern::Literal(ToolValueLiteral(
                                value.to_string(),
                            ))),
                        ),
                        None => (long, None),
                    };
                    Ok(ToolArgPattern::LongFlag {
                        name: ToolIdentifier::parse(name)?,
                        value,
                    })
                } else if let Some(short) = arg.strip_prefix('-') {
                    if short.is_empty() || !short.chars().all(|c| c.is_ascii_alphabetic()) {
                        return Err((*arg).to_string());
                    }
                    Ok(ToolArgPattern::ShortFlags {
                        flags: short.chars().collect(),
                        value: None,
                    })
                } else if arg.is_empty() {
                    Err((*arg).to_string())
                } else {
                    Ok(ToolArgPattern::Positional(ToolValuePattern::Literal(
                        ToolValueLiteral((*arg).to_string()),
                    )))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { command_path, args })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ToolArgPattern<V = ToolValuePattern> {
    ShortFlags {
        flags: Vec<char>,
        value: Option<V>,
    },
    LongFlag {
        name: ToolIdentifier,
        value: Option<V>,
    },
    Positional(V),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ToolValuePattern {
    Literal(ToolValueLiteral),
    Star,
    GlobStar,
    Glob(Vec<ToolGlobToken>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct ToolValueLiteral(pub String);

impl ToolResourcePattern {
    pub fn any() -> Self {
        Self::AnyInvocation
    }

    pub fn parse_with_definition(
        resource: &str,
        definition: Option<&crate::schema::tool::Tool>,
    ) -> Result<Self, ToolPatternError> {
        if resource == "*" {
            return Ok(Self::AnyInvocation);
        }
        if resource.trim().is_empty() {
            return Err(ToolPatternError::Invalid("empty tool resource".into()));
        }
        let parsed = parse_tool_invocation_pattern(resource).map_err(ToolPatternError::Invalid)?;
        parsed.normalize(definition).map(Self::Invocation)
    }
}

impl ResourcePattern for ToolResourcePattern {
    fn parse_resource(resource: &str) -> Result<Self, CardParseError> {
        Self::parse_with_definition(resource, None).map_err(|_| CardParseError::InvalidResource {
            class: ToolClass::NAME.to_string(),
            resource: resource.to_string(),
        })
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::AnyInvocation, _) => true,
            (Self::Invocation(a), Self::Invocation(b)) => {
                a.subsumes_invocation_pattern(b).unwrap_or(false)
            }
            (Self::Invocation(a), Self::Request(b)) => a.definitely_matches(b).unwrap_or(false),
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ToolVerb {
    Invoke,
    View,
    Interrupt,
    Resume,
}
impl VerbPattern for ToolVerb {
    fn parse_verb(verb: &str) -> Option<Self> {
        match verb {
            "invoke" => Some(Self::Invoke),
            "view" => Some(Self::View),
            "interrupt" => Some(Self::Interrupt),
            "resume" => Some(Self::Resume),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct ToolClass;

impl PermissionClass for ToolClass {
    type Verb = ToolVerb;
    type Owner = ToolOwnerPattern;
    type Resource = ToolResourcePattern;
    const NAME: &'static str = "tool";

    fn into_permission(pattern: ClassPermissionPattern<Self>) -> PermissionPattern {
        PermissionPattern::Tool(pattern)
    }

    fn into_polymorphic_permission(
        pattern: PolymorphicClassPermissionPattern<Self>,
    ) -> PolymorphicPermissionPattern {
        PolymorphicPermissionPattern::Tool(pattern)
    }
}

fn parse_tool_invocation_pattern(value: &str) -> Result<ToolInvocationPattern, String> {
    let tokens = tokenize(value)?;
    let mut tokens = tokens.iter().map(String::as_str).peekable();
    let command_path = match tokens.peek().copied() {
        Some(".") => {
            tokens.next();
            None
        }
        Some(first) if !first.starts_with('-') => {
            let command = tokens.next().unwrap();
            Some(
                command
                    .split('.')
                    .map(ToolIdentifier::parse)
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        _ => None,
    };

    let mut args = Vec::new();
    let mut positional_only = false;
    while let Some(token) = tokens.next() {
        if token == "--" && !positional_only {
            positional_only = true;
        } else if positional_only {
            args.push(ToolArgPattern::Positional(parse_tool_value_pattern(token)?));
        } else if let Some(long) = token.strip_prefix("--") {
            let (name, value) = split_flag_value(long, &mut tokens)?;
            args.push(ToolArgPattern::LongFlag {
                name: ToolIdentifier::parse(name)?,
                value,
            });
        } else if let Some(short) = token.strip_prefix('-') {
            let (short, flag_value) = split_flag_value(short, &mut tokens)?;
            if short.is_empty() || !short.chars().all(|c| c.is_ascii_alphabetic()) {
                return Err(value.to_string());
            }
            args.push(ToolArgPattern::ShortFlags {
                flags: short.chars().collect(),
                value: flag_value,
            });
        } else {
            args.push(ToolArgPattern::Positional(parse_tool_value_pattern(token)?));
        }
    }

    Ok(ToolInvocationPattern { command_path, args })
}

fn split_flag_value<'a, I>(
    token: &'a str,
    _tokens: &mut std::iter::Peekable<I>,
) -> Result<(&'a str, Option<ToolValuePattern>), String>
where
    I: Iterator<Item = &'a str>,
{
    if let Some((name, value)) = token.split_once('=') {
        Ok((name, Some(parse_tool_value_pattern(value)?)))
    } else {
        Ok((token, None))
    }
}

fn parse_tool_value_pattern(value: &str) -> Result<ToolValuePattern, String> {
    ToolValuePattern::parse_glob(value).map_err(|e| e.to_string())
}

fn tokenize(value: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                token.push(c);
                token.push(chars.next().ok_or("incomplete escape")?);
                started = true;
            }
            '\'' | '"' if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                started = true;
            }
            c if c.is_whitespace() && quote.is_none() => {
                if started {
                    tokens.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            c => {
                token.push(c);
                started = true;
            }
        }
        if token.len() > 8192 || tokens.len() > 256 {
            return Err("tool permission syntax exceeds complexity limit".into());
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if started {
        tokens.push(token);
    }
    Ok(tokens)
}

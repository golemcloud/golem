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

use super::{Grant, OwnerPattern, ResourcePattern};
use crate::base_model::authority::Class;
use crate::base_model::caller::Pair;
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("unbalanced grant delimiters")]
    UnbalancedDelimiters,
    #[error("missing grant separator {0}")]
    MissingSeparator(&'static str),
    #[error("unknown grant class {0}")]
    UnknownClass(String),
    #[error("unknown verb {verb} for class {class}")]
    UnknownVerb { class: String, verb: String },
    #[error("invalid owner {0}")]
    InvalidOwner(String),
    #[error("invalid owner {owner} for class {class}")]
    InvalidOwnerForClass { class: String, owner: String },
    #[error("invalid recipient {0}")]
    InvalidRecipient(String),
    #[error("invalid pair pattern")]
    InvalidPair,
    #[error("a quoted pair-pattern string must not contain '*'")]
    QuotedWildcard,
    #[error("a resource must not contain a placeholder")]
    PlaceholderInResource,
    #[error("invalid resource {resource} for class {class}")]
    InvalidResource { class: String, resource: String },
}

/// Splits only outside quoted strings and nested delimiters. Colons in an issuer and commas
/// in a pair must not become grant or recipient separators.
pub(super) fn split_at_top_level(
    text: &str,
    separator: char,
) -> Result<Option<(&str, &str)>, ParseError> {
    let mut stack = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        if c == separator && stack.is_empty() {
            return Ok(Some((&text[..index], &text[index + c.len_utf8()..])));
        }
        match c {
            '"' => quoted = true,
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            ')' | ']' | '}' if stack.pop() != Some(c) => {
                return Err(ParseError::UnbalancedDelimiters);
            }
            _ => {}
        }
    }
    if quoted || !stack.is_empty() {
        return Err(ParseError::UnbalancedDelimiters);
    }
    Ok(None)
}

/// Uses the caller pair parser for the canonical JSON string rules.
pub(super) fn quoted_text(text: &str) -> Result<String, ParseError> {
    format!("({text},\"\")")
        .parse::<Pair>()
        .map(|pair| pair.issuer)
        .map_err(|_| ParseError::InvalidPair)
}

impl FromStr for Grant {
    type Err = ParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (head, tail) =
            split_at_top_level(text, '@')?.ok_or(ParseError::MissingSeparator("@"))?;
        let (class, owner) = head
            .trim()
            .split_once('(')
            .ok_or(ParseError::MissingSeparator("("))?;
        let owner = owner
            .strip_suffix(')')
            .ok_or(ParseError::UnbalancedDelimiters)?;
        let class = Class::ALL
            .iter()
            .copied()
            .find(|c| c.name() == class)
            .ok_or_else(|| ParseError::UnknownClass(class.into()))?;
        let owner = OwnerPattern::parse_for_class(class, owner)?;
        owner.validate_for_class(class)?;
        let (recipient, tail) =
            split_at_top_level(tail, ':')?.ok_or(ParseError::MissingSeparator(":"))?;
        let recipient = recipient.trim().parse()?;
        let (verb, resource) = tail
            .split_once(':')
            .ok_or(ParseError::MissingSeparator(":"))?;
        let verb = verb.trim();
        let verb = if verb == "*" {
            None
        } else {
            Some(
                class
                    .verbs()
                    .into_iter()
                    .find(|v| v.name() == verb)
                    .ok_or_else(|| ParseError::UnknownVerb {
                        class: class.name().into(),
                        verb: verb.into(),
                    })?,
            )
        };
        let resource = resource.trim();
        if ["?account", "?app", "?env", "?agent", "?component", "${"]
            .iter()
            .any(|slot| resource.contains(slot))
        {
            return Err(ParseError::PlaceholderInResource);
        }
        let resource = ResourcePattern::parse(class, resource)?;
        Ok(Self {
            class,
            owner,
            recipient,
            verb,
            resource,
            agent_fingerprints: BTreeMap::new(),
        })
    }
}

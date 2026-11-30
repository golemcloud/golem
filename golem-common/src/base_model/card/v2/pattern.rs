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

use super::{OwnerPattern, ParseError};
use crate::base_model::caller::Pair;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PairPart {
    Star,
    Text(String),
}

impl FromStr for PairPart {
    type Err = ParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "*" {
            return Ok(Self::Star);
        }
        let value = super::parsing::quoted_text(text)?;
        if value.contains('*') {
            return Err(ParseError::QuotedWildcard);
        }
        Ok(Self::Text(value))
    }
}

impl Display for PairPart {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Star => f.write_str("*"),
            Self::Text(text) => {
                let pair = Pair::new(text, "").to_string();
                f.write_str(&pair[1..pair.len() - 4])
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PairPattern {
    pub issuer: PairPart,
    pub subject: PairPart,
}

impl FromStr for PairPattern {
    type Err = ParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let inner = text
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .ok_or(ParseError::InvalidPair)?;
        let (issuer, subject) =
            super::parsing::split_at_top_level(inner, ',')?.ok_or(ParseError::InvalidPair)?;
        Ok(Self {
            issuer: issuer.parse()?,
            subject: subject.parse()?,
        })
    }
}

impl Display for PairPattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "({},{})", self.issuer, self.subject)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PrincipalPattern {
    Pair(PairPattern),
    Selector(OwnerPattern),
}

impl FromStr for PrincipalPattern {
    type Err = ParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.starts_with('(') {
            return text.parse().map(Self::Pair);
        }
        let selector: OwnerPattern = text.parse()?;
        if matches!(
            selector,
            OwnerPattern::ToolSelf | OwnerPattern::ToolField(_) | OwnerPattern::Entity(_)
        ) {
            return Err(ParseError::InvalidRecipient(text.into()));
        }
        Ok(Self::Selector(selector))
    }
}

impl Display for PrincipalPattern {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pair(pair) => Display::fmt(pair, f),
            Self::Selector(selector) => Display::fmt(selector, f),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum Recipient {
    Any,
    Set(Vec<PrincipalPattern>),
}

impl FromStr for Recipient {
    type Err = ParseError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "*" {
            return Ok(Self::Any);
        }
        if let Some(inner) = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let mut patterns = Vec::new();
            let mut rest = inner;
            while let Some((part, tail)) = super::parsing::split_at_top_level(rest, ',')? {
                patterns.push(part.trim().parse()?);
                rest = tail;
            }
            patterns.push(rest.trim().parse()?);
            if patterns.len() < 2 {
                return Err(ParseError::InvalidRecipient(text.into()));
            }
            return Ok(Self::Set(patterns));
        }
        Ok(Self::Set(vec![text.parse()?]))
    }
}

impl Display for Recipient {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Set(patterns) => {
                if patterns.len() > 1 {
                    f.write_str("[")?;
                }
                for (i, pattern) in patterns.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    Display::fmt(pattern, f)?;
                }
                if patterns.len() > 1 {
                    f.write_str("]")?;
                }
                Ok(())
            }
        }
    }
}

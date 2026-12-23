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
use crate::model::card::owner::FilesystemOwnerPattern;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum FilesystemResourcePattern {
    Path(FilesystemPathPattern),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct FilesystemPathPattern {
    pub segments: Vec<FilesystemPathSegmentPattern>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum FilesystemPathSegmentPattern {
    Literal(String),
    Star,
    GlobStar,
}

impl FilesystemPathPattern {
    pub fn parse(value: &str) -> Result<Self, String> {
        let Some(path) = value.strip_prefix('/') else {
            return Err(value.to_string());
        };
        let segments = if path.is_empty() {
            Vec::new()
        } else {
            path.split('/')
                .map(parse_filesystem_path_segment)
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Self { segments })
    }

    pub fn subsumes(&self, other: &Self) -> bool {
        filesystem_path_segments_subsume(&self.segments, &other.segments)
    }
}

impl FilesystemResourcePattern {
    pub fn any() -> Self {
        Self::Path(FilesystemPathPattern {
            segments: vec![FilesystemPathSegmentPattern::GlobStar],
        })
    }
}

impl ResourcePattern for FilesystemResourcePattern {
    fn parse_resource(resource: &str) -> Result<Self, CardParseError> {
        FilesystemPathPattern::parse(resource)
            .map(FilesystemResourcePattern::Path)
            .map_err(|_| CardParseError::InvalidResource {
                class: FilesystemClass::NAME.to_string(),
                resource: resource.to_string(),
            })
    }

    fn subsumes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Path(a), Self::Path(b)) => a.subsumes(b),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum FilesystemVerb {
    Read,
    Write,
    List,
    Stat,
    Delete,
}
impl VerbPattern for FilesystemVerb {
    fn parse_verb(verb: &str) -> Option<Self> {
        match verb {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "list" => Some(Self::List),
            "stat" => Some(Self::Stat),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct FilesystemClass;

impl PermissionClass for FilesystemClass {
    type Verb = FilesystemVerb;
    type Owner = FilesystemOwnerPattern;
    type Resource = FilesystemResourcePattern;
    const NAME: &'static str = "filesystem";

    fn into_permission(pattern: ClassPermissionPattern<Self>) -> PermissionPattern {
        PermissionPattern::Filesystem(pattern)
    }

    fn into_polymorphic_permission(
        pattern: PolymorphicClassPermissionPattern<Self>,
    ) -> PolymorphicPermissionPattern {
        PolymorphicPermissionPattern::Filesystem(pattern)
    }
}

fn parse_filesystem_path_segment(value: &str) -> Result<FilesystemPathSegmentPattern, String> {
    if value.is_empty() {
        Err(value.to_string())
    } else if value == "*" {
        Ok(FilesystemPathSegmentPattern::Star)
    } else if value == "**" {
        Ok(FilesystemPathSegmentPattern::GlobStar)
    } else if has_bare_asterisk(value) || value.contains('/') {
        Err(value.to_string())
    } else {
        Ok(FilesystemPathSegmentPattern::Literal(value.to_string()))
    }
}

/// Whether the literal segment `value` has an asterisk that no backslash escapes. A literal keeps
/// the escaped text of a file name, in which `\*` is an asterisk and `\\` is a backslash.
fn has_bare_asterisk(value: &str) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                bytes.next();
            }
            b'*' => return true,
            _ => {}
        }
    }
    false
}

/// Whether the path pattern `parent` matches every path that `child` matches. A `**` in `parent`
/// takes any run of child segments, also an empty one; any other segment takes one child segment
/// that it subsumes. A `**` in `child` is one segment that only a `**` in `parent` takes.
///
/// The loop walks both patterns and remembers the last `**` of `parent`. On a mismatch, that `**`
/// takes one more child segment and the walk goes on after it. An earlier `**` never needs to take
/// more, because the last one can take whatever the rest needs. So the work is at most the product
/// of the two lengths, without recursion and without allocation.
fn filesystem_path_segments_subsume(
    parent: &[FilesystemPathSegmentPattern],
    child: &[FilesystemPathSegmentPattern],
) -> bool {
    let mut parent_index = 0;
    let mut child_index = 0;
    // The parent position after the last `**`, and the child position where that `**` stops.
    let mut last_globstar: Option<(usize, usize)> = None;
    while child_index < child.len() {
        match parent.get(parent_index) {
            Some(FilesystemPathSegmentPattern::GlobStar) => {
                if parent_index + 1 == parent.len() {
                    // A `**` at the end takes everything that is left.
                    return true;
                }
                parent_index += 1;
                last_globstar = Some((parent_index, child_index));
            }
            Some(segment) if segment_subsumes(segment, &child[child_index]) => {
                parent_index += 1;
                child_index += 1;
            }
            _ => match last_globstar {
                Some((after_globstar, globstar_end)) => {
                    parent_index = after_globstar;
                    child_index = globstar_end + 1;
                    last_globstar = Some((after_globstar, child_index));
                }
                None => return false,
            },
        }
    }
    parent[parent_index..]
        .iter()
        .all(|segment| matches!(segment, FilesystemPathSegmentPattern::GlobStar))
}

fn segment_subsumes(
    left: &FilesystemPathSegmentPattern,
    right: &FilesystemPathSegmentPattern,
) -> bool {
    match (left, right) {
        (FilesystemPathSegmentPattern::Star, FilesystemPathSegmentPattern::Literal(_)) => true,
        (FilesystemPathSegmentPattern::Star, FilesystemPathSegmentPattern::Star) => true,
        (
            FilesystemPathSegmentPattern::Literal(left),
            FilesystemPathSegmentPattern::Literal(right),
        ) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use test_r::test;

    use FilesystemPathSegmentPattern as S;

    /// The earlier recursive comparison, kept as the reference for the answers.
    fn reference_subsumes(left: &[S], left_index: usize, right: &[S], right_index: usize) -> bool {
        let Some(left_segment) = left.get(left_index) else {
            return right_index == right.len();
        };
        match left_segment {
            S::GlobStar => {
                left_index + 1 == left.len()
                    || reference_subsumes(left, left_index + 1, right, right_index)
                    || (right_index < right.len()
                        && reference_subsumes(left, left_index, right, right_index + 1))
            }
            _ => {
                right
                    .get(right_index)
                    .is_some_and(|right_segment| segment_subsumes(left_segment, right_segment))
                    && reference_subsumes(left, left_index + 1, right, right_index + 1)
            }
        }
    }

    fn all_patterns(max_len: usize) -> Vec<Vec<S>> {
        let alphabet = [
            S::Literal("a".to_string()),
            S::Literal("b".to_string()),
            S::Star,
            S::GlobStar,
        ];
        let mut patterns = vec![Vec::new()];
        let mut last = vec![Vec::new()];
        for _ in 0..max_len {
            last = last
                .iter()
                .flat_map(|pattern: &Vec<S>| {
                    alphabet.iter().map(move |segment| {
                        let mut longer = pattern.clone();
                        longer.push(segment.clone());
                        longer
                    })
                })
                .collect();
            patterns.extend(last.iter().cloned());
        }
        patterns
    }

    /// Runs `f` in a thread with a 2 MiB stack and fails when it does not return within the
    /// limit.
    fn returns_within<F>(limit: Duration, f: F) -> bool
    where
        F: FnOnce() -> bool + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let _ = sender.send(f());
            })
            .unwrap();
        receiver
            .recv_timeout(limit)
            .expect("the path comparison did not return in time")
    }

    #[test]
    fn subsumption_gives_the_reference_answers_for_all_short_patterns() {
        let patterns = all_patterns(5);
        for parent in &patterns {
            for child in &patterns {
                assert_eq!(
                    filesystem_path_segments_subsume(parent, child),
                    reference_subsumes(parent, 0, child, 0),
                    "parent {parent:?}, child {child:?}"
                );
            }
        }
    }

    #[test]
    fn subsumption_with_many_globstars_returns_quickly() {
        let mut parent = Vec::new();
        for _ in 0..40 {
            parent.push(S::GlobStar);
            parent.push(S::Literal("a".to_string()));
        }
        parent.push(S::Literal("b".to_string()));
        let mut child = vec![S::Literal("a".to_string()); 80];
        child.push(S::Literal("c".to_string()));

        let answer = returns_within(Duration::from_secs(10), move || {
            filesystem_path_segments_subsume(&parent, &child)
        });
        assert!(!answer);
    }

    #[test]
    fn subsumption_of_very_long_paths_needs_no_deep_stack() {
        let parent = vec![S::Literal("a".to_string()); 100_000];
        let child = parent.clone();
        let mut other = parent.clone();
        other[99_999] = S::Literal("b".to_string());

        let answers = returns_within(Duration::from_secs(10), move || {
            filesystem_path_segments_subsume(&parent, &child)
                && !filesystem_path_segments_subsume(&parent, &other)
        });
        assert!(answers);
    }
}

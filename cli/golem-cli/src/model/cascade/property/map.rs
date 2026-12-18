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

use crate::model::cascade::layer::Layer;
use crate::model::cascade::property::{Property, PropertyOrigin};
use indexmap::IndexMap;
use serde::Serialize;
use serde_derive::Deserialize;
use std::hash::Hash;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MapMergeMode {
    #[default]
    Upsert,
    Replace,
    Remove,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum MapPropertyTraceElem<L: Layer, K, V> {
    #[serde(rename_all = "camelCase")]
    Upsert {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        #[serde(skip_serializing_if = "IndexMap::is_empty")]
        inserted_entries: IndexMap<K, V>,
        #[serde(skip_serializing_if = "IndexMap::is_empty")]
        updated_entries: IndexMap<K, V>,
    },
    #[serde(rename_all = "camelCase")]
    Replace {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        new_entries: IndexMap<K, V>,
    },
    #[serde(rename_all = "camelCase")]
    Remove {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        removed_entries: IndexMap<K, V>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapProperty<L: Layer, K: Serialize, V: Serialize> {
    value: IndexMap<K, V>,
    trace: Vec<MapPropertyTraceElem<L, K, V>>,
}

impl<L: Layer, K: Serialize, V: Serialize> Default for MapProperty<L, K, V> {
    fn default() -> Self {
        Self {
            value: IndexMap::new(),
            trace: vec![],
        }
    }
}

impl<L: Layer, K: Serialize, V: Serialize> MapProperty<L, K, V> {
    pub fn for_each_value_mut(&mut self, mut visit: impl FnMut(&K, &mut V)) {
        for (key, value) in &mut self.value {
            visit(key, value);
        }
        for element in &mut self.trace {
            match element {
                MapPropertyTraceElem::Upsert {
                    inserted_entries,
                    updated_entries,
                    ..
                } => {
                    for (key, value) in inserted_entries
                        .iter_mut()
                        .chain(updated_entries.iter_mut())
                    {
                        visit(key, value);
                    }
                }
                MapPropertyTraceElem::Replace { new_entries, .. } => {
                    for (key, value) in new_entries {
                        visit(key, value);
                    }
                }
                MapPropertyTraceElem::Remove {
                    removed_entries, ..
                } => {
                    for (key, value) in removed_entries {
                        visit(key, value);
                    }
                }
            }
        }
    }

    /// Visits each resolved entry. When a visit fails, the error carries the layer that last
    /// set the entry, or no origin if the property held it before its first layer.
    pub fn try_for_each_resolved_value_mut<E>(
        &mut self,
        mut visit: impl FnMut(&mut V) -> Result<(), E>,
    ) -> Result<(), (E, Option<PropertyOrigin<'_, L>>)>
    where
        K: Eq + Hash,
    {
        let mut failed = None;
        for (key, value) in &mut self.value {
            if let Err(err) = visit(value) {
                failed = Some((key, err));
                break;
            }
        }
        let Some((key, err)) = failed else {
            return Ok(());
        };
        let origin = self.trace.iter().rev().find_map(|element| match element {
            MapPropertyTraceElem::Upsert {
                id,
                selection,
                inserted_entries,
                updated_entries,
            } if inserted_entries.contains_key(key) || updated_entries.contains_key(key) => {
                Some(PropertyOrigin {
                    id,
                    selection: selection.as_ref(),
                })
            }
            MapPropertyTraceElem::Replace {
                id,
                selection,
                new_entries,
            } if new_entries.contains_key(key) => Some(PropertyOrigin {
                id,
                selection: selection.as_ref(),
            }),
            _ => None,
        });
        Err((err, origin))
    }

    pub fn new(map: IndexMap<K, V>) -> Self {
        Self {
            value: map,
            trace: vec![],
        }
    }
}

impl<L: Layer, K: Serialize, V: Serialize> From<IndexMap<K, V>> for MapProperty<L, K, V> {
    fn from(value: IndexMap<K, V>) -> Self {
        Self::new(value)
    }
}

impl<L: Layer, K: Eq + Hash + Clone + Serialize, V: Clone + Serialize> Property<L>
    for MapProperty<L, K, V>
{
    type Value = IndexMap<K, V>;
    type PropertyLayer = (MapMergeMode, IndexMap<K, V>);
    type TraceElem = MapPropertyTraceElem<L, K, V>;

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn trace(&self) -> &[Self::TraceElem] {
        self.trace.as_slice()
    }

    fn apply_layer(
        &mut self,
        id: &L::Id,
        selection: Option<&L::AppliedSelection>,
        layer: Self::PropertyLayer,
    ) {
        let (mode, map) = layer;
        match mode {
            MapMergeMode::Upsert => {
                let mut inserted_entries = IndexMap::new();
                let mut updated_entries = IndexMap::new();
                for (key, value) in map {
                    if self.value.insert(key.clone(), value.clone()).is_some() {
                        updated_entries.insert(key, value);
                    } else {
                        inserted_entries.insert(key, value);
                    }
                }
                self.trace.push(MapPropertyTraceElem::Upsert {
                    id: id.clone(),
                    selection: selection.cloned(),
                    inserted_entries,
                    updated_entries,
                });
            }
            MapMergeMode::Replace => {
                self.value = map.clone();
                self.trace.push(MapPropertyTraceElem::Replace {
                    id: id.clone(),
                    selection: selection.cloned(),
                    new_entries: map,
                })
            }
            MapMergeMode::Remove => {
                let mut removed_entries = IndexMap::new();
                for (key, _) in map {
                    if let Some(value) = self.value.shift_remove(&key) {
                        removed_entries.insert(key, value);
                    }
                }
                self.trace.push(MapPropertyTraceElem::Remove {
                    id: id.clone(),
                    selection: selection.cloned(),
                    removed_entries,
                })
            }
        }
    }

    fn compact_trace(&mut self) {
        self.trace.retain(|elem| match elem {
            MapPropertyTraceElem::Upsert {
                inserted_entries,
                updated_entries,
                ..
            } => !inserted_entries.is_empty() || !updated_entries.is_empty(),
            MapPropertyTraceElem::Replace { .. } => true,
            MapPropertyTraceElem::Remove {
                removed_entries, ..
            } => !removed_entries.is_empty(),
        })
    }
}

#[cfg(test)]
mod test {
    use super::{MapMergeMode, MapProperty};
    use crate::model::cascade::property::Property;
    use crate::model::cascade::property::test_support::TestLayer;
    use indexmap::IndexMap;
    use test_r::test;

    #[test]
    fn compact_trace_removes_empty_remove() {
        let mut prop: MapProperty<TestLayer, String, i32> = IndexMap::new().into();
        let id = "layer-a".to_string();

        prop.apply_layer(
            &id,
            None,
            (
                MapMergeMode::Remove,
                IndexMap::from_iter([(String::from("x"), 1)]),
            ),
        );

        assert_eq!(prop.trace().len(), 1);
        prop.compact_trace();
        assert_eq!(prop.trace().len(), 0);
    }

    #[test]
    fn upsert_then_remove_updates_map() {
        let mut prop: MapProperty<TestLayer, String, i32> = IndexMap::new().into();
        let id = "layer-a".to_string();

        prop.apply_layer(
            &id,
            None,
            (
                MapMergeMode::Upsert,
                IndexMap::from_iter([(String::from("x"), 1), (String::from("y"), 2)]),
            ),
        );
        prop.apply_layer(
            &id,
            None,
            (
                MapMergeMode::Remove,
                IndexMap::from_iter([(String::from("x"), 0)]),
            ),
        );

        assert_eq!(prop.value().get("x"), None);
        assert_eq!(prop.value().get("y"), Some(&2));
    }
}

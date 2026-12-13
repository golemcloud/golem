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
use serde::Serialize;
use serde_derive::Deserialize;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VecMergeMode {
    #[default]
    Append,
    Prepend,
    Replace,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum VecPropertyTraceElem<L: Layer, T> {
    #[serde(rename_all = "camelCase")]
    Append {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        appended_elems: Vec<T>,
    },
    #[serde(rename_all = "camelCase")]
    Prepend {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        prepended_elems: Vec<T>,
    },
    #[serde(rename_all = "camelCase")]
    Replace {
        id: L::Id,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<L::AppliedSelection>,
        new_elems: Vec<T>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VecProperty<L: Layer, T: Serialize> {
    value: Vec<T>,
    trace: Vec<VecPropertyTraceElem<L, T>>,
}

impl<L: Layer, T: Serialize> Default for VecProperty<L, T> {
    fn default() -> Self {
        Self {
            value: vec![],
            trace: vec![],
        }
    }
}

impl<L: Layer, T: Serialize> VecProperty<L, T> {
    pub fn for_each_value_mut(&mut self, mut visit: impl FnMut(&mut T)) {
        for value in &mut self.value {
            visit(value);
        }
        for element in &mut self.trace {
            let values = match element {
                VecPropertyTraceElem::Append { appended_elems, .. } => appended_elems,
                VecPropertyTraceElem::Prepend {
                    prepended_elems, ..
                } => prepended_elems,
                VecPropertyTraceElem::Replace { new_elems, .. } => new_elems,
            };
            for value in values {
                visit(value);
            }
        }
    }

    /// Visits each resolved element with the layer that contributed it. Elements that the
    /// property held before its first layer have no origin.
    pub fn try_for_each_value_with_origin_mut<E>(
        &mut self,
        mut visit: impl FnMut(&mut T, Option<PropertyOrigin<'_, L>>) -> Result<(), E>,
    ) -> Result<(), E> {
        let replaced = self
            .trace
            .iter()
            .any(|element| matches!(element, VecPropertyTraceElem::Replace { .. }));
        let contributed: usize = self
            .trace
            .iter()
            .map(|element| match element {
                VecPropertyTraceElem::Append { appended_elems, .. } => appended_elems.len(),
                VecPropertyTraceElem::Prepend {
                    prepended_elems, ..
                } => prepended_elems.len(),
                VecPropertyTraceElem::Replace { .. } => 0,
            })
            .sum();
        let initial = if replaced {
            0
        } else {
            self.value.len().saturating_sub(contributed)
        };

        let mut origins: Vec<Option<PropertyOrigin<'_, L>>> = vec![None; initial];
        for element in &self.trace {
            match element {
                VecPropertyTraceElem::Append {
                    id,
                    selection,
                    appended_elems,
                } => origins.extend(std::iter::repeat_n(
                    Some(PropertyOrigin {
                        id,
                        selection: selection.as_ref(),
                    }),
                    appended_elems.len(),
                )),
                VecPropertyTraceElem::Prepend {
                    id,
                    selection,
                    prepended_elems,
                } => {
                    origins.splice(
                        0..0,
                        std::iter::repeat_n(
                            Some(PropertyOrigin {
                                id,
                                selection: selection.as_ref(),
                            }),
                            prepended_elems.len(),
                        ),
                    );
                }
                VecPropertyTraceElem::Replace {
                    id,
                    selection,
                    new_elems,
                } => {
                    origins = vec![
                        Some(PropertyOrigin {
                            id,
                            selection: selection.as_ref(),
                        });
                        new_elems.len()
                    ]
                }
            }
        }
        if origins.len() != self.value.len() {
            origins = vec![None; self.value.len()];
        }

        for (value, origin) in self.value.iter_mut().zip(origins) {
            visit(value, origin)?;
        }
        Ok(())
    }

    pub fn new(vec: Vec<T>) -> Self {
        Self {
            value: vec,
            trace: vec![],
        }
    }
}

impl<L: Layer, T: Serialize> From<Vec<T>> for VecProperty<L, T> {
    fn from(value: Vec<T>) -> Self {
        Self::new(value)
    }
}

impl<L: Layer, T: Serialize + Clone> Property<L> for VecProperty<L, T> {
    type Value = Vec<T>;
    type PropertyLayer = (VecMergeMode, Vec<T>);
    type TraceElem = VecPropertyTraceElem<L, T>;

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
        let (mode, elems) = layer;
        match mode {
            VecMergeMode::Append => {
                self.value.extend(elems.clone());
                self.trace.push(VecPropertyTraceElem::Append {
                    id: id.clone(),
                    selection: selection.cloned(),
                    appended_elems: elems,
                });
            }
            VecMergeMode::Prepend => {
                let mut new_vec = elems.clone();
                new_vec.extend(self.value.clone());
                self.trace.push(VecPropertyTraceElem::Prepend {
                    id: id.clone(),
                    selection: selection.cloned(),
                    prepended_elems: elems,
                });
                self.value = new_vec;
            }
            VecMergeMode::Replace => {
                self.trace.push(VecPropertyTraceElem::Replace {
                    id: id.clone(),
                    selection: selection.cloned(),
                    new_elems: elems.clone(),
                });
                self.value = elems;
            }
        }
    }

    fn compact_trace(&mut self) {
        self.trace.retain(|elem| match elem {
            VecPropertyTraceElem::Append { appended_elems, .. } => !appended_elems.is_empty(),
            VecPropertyTraceElem::Prepend {
                prepended_elems, ..
            } => !prepended_elems.is_empty(),
            VecPropertyTraceElem::Replace { .. } => true,
        })
    }
}

#[cfg(test)]
mod test {
    use super::{VecMergeMode, VecProperty};
    use crate::model::cascade::property::Property;
    use crate::model::cascade::property::test_support::TestLayer;
    use test_r::test;

    #[test]
    fn compact_trace_removes_empty_append_and_prepend() {
        let mut prop: VecProperty<TestLayer, i32> = vec![].into();
        let id = "layer-a".to_string();

        prop.apply_layer(&id, None, (VecMergeMode::Append, vec![]));
        prop.apply_layer(&id, None, (VecMergeMode::Prepend, vec![]));
        prop.apply_layer(&id, None, (VecMergeMode::Replace, vec![]));

        assert_eq!(prop.trace().len(), 3);
        prop.compact_trace();
        assert_eq!(prop.trace().len(), 1);
    }

    #[test]
    fn prepend_then_append_keeps_expected_order() {
        let mut prop: VecProperty<TestLayer, i32> = vec![2].into();
        let id = "layer-a".to_string();

        prop.apply_layer(&id, None, (VecMergeMode::Prepend, vec![1]));
        prop.apply_layer(&id, None, (VecMergeMode::Append, vec![3]));

        assert_eq!(prop.value(), &vec![1, 2, 3]);
    }
}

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

use crate::base_model::OplogIndex;
use golem_schema_derive::{FromSchema, IntoSchema};
use range_set_blaze::RangeSetBlaze;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::btree_map::{IntoValues, Values};
use std::fmt::{Display, Formatter};
use std::ops::Bound::{Included, Unbounded};
use std::ops::RangeInclusive;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct OplogRegion {
    pub start: OplogIndex,
    pub end: OplogIndex,
}

impl OplogRegion {
    pub fn contains(&self, target: OplogIndex) -> bool {
        self.start <= target && target <= self.end
    }

    pub fn union(&self, other: &OplogRegion) -> Option<OplogRegion> {
        if self.contains(other.start) || other.contains(self.start) {
            Some(OplogRegion {
                start: self.start.min(other.start),
                end: self.end.max(other.end),
            })
        } else {
            None
        }
    }

    pub fn from_index_range(range: RangeInclusive<OplogIndex>) -> OplogRegion {
        OplogRegion {
            start: *range.start(),
            end: *range.end(),
        }
    }

    pub fn from_range(range: RangeInclusive<u64>) -> OplogRegion {
        OplogRegion {
            start: OplogIndex::from_u64(*range.start()),
            end: OplogIndex::from_u64(*range.end()),
        }
    }

    pub fn to_range(&self) -> RangeInclusive<u64> {
        self.start.into()..=self.end.into()
    }
}

impl Display for OplogRegion {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} => {}>", self.start, self.end)
    }
}

/// Temporary builder for building up a `DeletedRegions` structure using an efficient data
/// structure for merging ranges as they are added.
pub struct DeletedRegionsBuilder {
    regions: RangeSetBlaze<u64>,
}

impl Default for DeletedRegionsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DeletedRegionsBuilder {
    pub fn new() -> Self {
        Self {
            regions: RangeSetBlaze::new(),
        }
    }

    pub fn from_regions(regions: impl IntoIterator<Item = OplogRegion>) -> Self {
        Self {
            regions: RangeSetBlaze::from_iter(regions.into_iter().map(|region| region.to_range())),
        }
    }

    /// Adds a new region to the list of deleted regions
    pub fn add(&mut self, region: OplogRegion) {
        self.regions.ranges_insert(region.to_range());
    }

    pub fn build(self) -> DeletedRegions {
        DeletedRegions::from_regions(self.regions.into_ranges().map(OplogRegion::from_range))
    }
}

/// Regions dropped from the oplog or skipped during replay. Regions can be stacked to introduce
/// temporary overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct DeletedRegions {
    regions: Vec<BTreeMap<OplogIndex, OplogRegion>>,
}

impl Default for DeletedRegions {
    fn default() -> Self {
        Self::new()
    }
}

impl DeletedRegions {
    /// Constructs an empty set of deleted regions
    pub fn new() -> Self {
        Self {
            regions: vec![BTreeMap::new()],
        }
    }

    /// Initializes from known list of deleted oplog regions
    pub fn from_regions(regions: impl IntoIterator<Item = OplogRegion>) -> Self {
        Self {
            regions: vec![BTreeMap::from_iter(
                regions.into_iter().map(|region| (region.start, region)),
            )],
        }
    }

    /// Adds a new region to the list of deleted regions
    pub fn add(&mut self, region: OplogRegion) {
        // We rebuild the map to make sure overlapping regions are properly merged
        let current = self.regions.pop().unwrap();
        let mut builder = DeletedRegionsBuilder::from_regions(current.into_values());
        builder.add(region);
        let mut temp = builder.build().regions;
        self.regions.push(temp.pop().unwrap());
    }

    /// Takes the entries at `indexes` out of the regions, so that replay reads them.
    pub fn uncover(&mut self, indexes: impl IntoIterator<Item = OplogIndex>) {
        let current = self.regions.pop().unwrap();
        let mut builder = DeletedRegionsBuilder::from_regions(current.into_values());
        for index in indexes {
            builder.regions.remove(index.into());
        }
        let mut temp = builder.build().regions;
        self.regions.push(temp.pop().unwrap());
    }

    /// Sets an override of the deleted regions.This is not stacked, if there was an override already
    /// it is going to be replaced. The override can be dropped using `drop_override`.
    pub fn set_override(&mut self, other: DeletedRegions) {
        if self.is_overridden() {
            self.drop_override();
        }

        if !other.is_empty() {
            let current = self.regions.last().unwrap();
            let mut builder = DeletedRegionsBuilder::from_regions(current.clone().into_values());
            for region in current.values() {
                builder.add(region.clone());
            }
            for region in other.into_regions() {
                builder.add(region);
            }

            self.regions.push(builder.build().regions.pop().unwrap());
        }
    }

    pub fn drop_override(&mut self) {
        self.regions.pop();
    }

    pub fn get_override(&self) -> Option<DeletedRegions> {
        if self.is_overridden() {
            self.regions.last().map(|regions| {
                DeletedRegionsBuilder::from_regions(regions.values().cloned().collect::<Vec<_>>())
                    .build()
            })
        } else {
            None
        }
    }

    pub fn merge_override(&mut self) {
        if let Some(regions) = self.regions.pop() {
            let current = self.regions.pop().unwrap();
            let mut builder = DeletedRegionsBuilder::from_regions(current.into_values());
            for region in regions.values() {
                builder.add(region.clone());
            }
            let mut temp = builder.build().regions;
            self.regions.push(temp.pop().unwrap());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.regions.last().unwrap().is_empty()
    }

    pub fn is_overridden(&self) -> bool {
        self.regions.len() > 1
    }

    /// Returns the list of deleted regions
    pub fn regions(&self) -> Values<'_, OplogIndex, OplogRegion> {
        self.regions.last().unwrap().values()
    }

    /// Becomes the list of deleted regions
    pub fn into_regions(mut self) -> IntoValues<OplogIndex, OplogRegion> {
        self.regions.pop().unwrap().into_values()
    }

    /// Gets the next deleted region after, possibly including, the given oplog index.
    /// Returns None if there are no more deleted regions.
    pub fn find_next_deleted_region(&self, from: OplogIndex) -> Option<OplogRegion> {
        self.regions
            .last()
            .unwrap()
            .range((Included(from), Unbounded))
            .next()
            .map(|(_, region)| region.clone())
    }

    /// Whether the override alone covers the entry at `oplog_index`.
    pub fn is_only_in_override(&self, oplog_index: OplogIndex) -> bool {
        self.is_overridden()
            && self.is_in_deleted_region(oplog_index)
            && !self.regions[..self.regions.len() - 1]
                .iter()
                .flat_map(|regions| regions.values())
                .any(|region| region.contains(oplog_index))
    }

    pub fn is_in_deleted_region(&self, oplog_index: OplogIndex) -> bool {
        self.regions
            .last()
            .unwrap()
            .values()
            .any(|region| region.contains(oplog_index))
    }
}

impl Display for DeletedRegions {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}]",
            self.regions
                .last()
                .unwrap()
                .values()
                .map(|region| region.to_string())
                .collect::<Vec<String>>()
                .join(", ")
        )
    }
}

#[cfg(feature = "full")]
pub mod protobuf {
    use crate::model::OplogIndex;
    use crate::model::regions::OplogRegion;

    impl From<golem_api_grpc::proto::golem::worker::OplogRegion> for OplogRegion {
        fn from(value: golem_api_grpc::proto::golem::worker::OplogRegion) -> Self {
            OplogRegion {
                start: OplogIndex::from_u64(value.start),
                end: OplogIndex::from_u64(value.end),
            }
        }
    }

    impl From<OplogRegion> for golem_api_grpc::proto::golem::worker::OplogRegion {
        fn from(value: OplogRegion) -> Self {
            golem_api_grpc::proto::golem::worker::OplogRegion {
                start: value.start.into(),
                end: value.end.into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use test_r::test;

    use crate::base_model::OplogIndex;
    use crate::base_model::regions::{DeletedRegions, DeletedRegionsBuilder, OplogRegion};

    fn oplog_region(start: u64, end: u64) -> OplogRegion {
        OplogRegion {
            start: OplogIndex::from_u64(start),
            end: OplogIndex::from_u64(end),
        }
    }

    #[test]
    pub fn builder_from_overlapping_ranges() {
        let mut builder = DeletedRegionsBuilder::new();
        builder.add(oplog_region(2, 8));
        builder.add(oplog_region(2, 14));
        builder.add(oplog_region(20, 22));
        let deleted_regions = builder.build();

        assert_eq!(
            deleted_regions.into_regions().collect::<Vec<_>>(),
            vec![oplog_region(2, 14), oplog_region(20, 22),]
        );
    }

    #[test]
    pub fn only_the_override_covers_what_no_deleted_region_has() {
        let index = OplogIndex::from_u64;
        let mut regions = DeletedRegions::from_regions([oplog_region(3, 4)]);
        assert!(!regions.is_only_in_override(index(3)));
        regions.set_override(DeletedRegions::from_regions([oplog_region(2, 6)]));
        let only_in_override: Vec<_> = (1..=7)
            .filter(|entry| regions.is_only_in_override(index(*entry)))
            .collect();
        assert_eq!(only_in_override, [2, 5, 6]);
    }

    #[test]
    pub fn builder_from_initial_state() {
        let mut builder =
            DeletedRegionsBuilder::from_regions(vec![oplog_region(2, 8), oplog_region(20, 22)]);

        builder.add(oplog_region(20, 24));
        builder.add(oplog_region(30, 40));

        let deleted_regions = builder.build();

        assert_eq!(
            deleted_regions.into_regions().collect::<Vec<_>>(),
            vec![
                oplog_region(2, 8),
                oplog_region(20, 24),
                oplog_region(30, 40),
            ]
        );
    }

    #[test]
    pub fn uncover_splits_the_regions_and_ignores_visible_entries() {
        let mut deleted_regions =
            DeletedRegionsBuilder::from_regions(vec![oplog_region(2, 8), oplog_region(20, 22)])
                .build();
        deleted_regions.uncover([2, 5, 6, 10, 22].map(OplogIndex::from_u64));
        assert_eq!(
            deleted_regions.into_regions().collect::<Vec<_>>(),
            vec![oplog_region(3, 4), oplog_region(7, 8), oplog_region(20, 21),]
        );
    }

    #[test]
    pub fn find_next_deleted_region() {
        let deleted_regions =
            DeletedRegionsBuilder::from_regions(vec![oplog_region(2, 8), oplog_region(20, 22)])
                .build();

        assert_eq!(
            deleted_regions.find_next_deleted_region(OplogIndex::from_u64(0)),
            Some(oplog_region(2, 8))
        );
        assert_eq!(
            deleted_regions.find_next_deleted_region(OplogIndex::from_u64(2)),
            Some(oplog_region(2, 8))
        );
        assert_eq!(
            deleted_regions.find_next_deleted_region(OplogIndex::from_u64(8)),
            Some(oplog_region(20, 22))
        );
        assert_eq!(
            deleted_regions.find_next_deleted_region(OplogIndex::from_u64(22)),
            None
        );
    }
}

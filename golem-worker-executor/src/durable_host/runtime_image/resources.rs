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

//! The host resource types that may enter the resource table.
//!
//! Every host resource that the executor gives a guest enters the resource table through
//! [`PushResource`], which takes only a [`HostResource`]. Each recipe module declares its types
//! with [`host_resources!`], and a test checks that [`super::recipes::recipes`] has exactly one
//! recipe for each declared type and none for another type. A clippy rule forbids `ResourceTable::push` and `ResourceTable::push_child`
//! elsewhere, so a new resource type without a recipe fails the build.

use wasmtime::component::{Resource, ResourceTable, ResourceTableError};

/// A host resource type that has a recipe in [`super::recipes::recipes`].
pub trait HostResource: Send + 'static {}

/// An entry that the executor keeps in the resource table but never gives a guest a handle of,
/// such as the deadline that a clock pollable waits on. An image holds no handle of it, so it
/// needs no recipe: the recipe of the resource that uses it makes it again.
pub trait InternalResource: Send + 'static {}

/// The only way into the resource table.
pub trait PushResource {
    fn push_resource<T: HostResource>(
        &mut self,
        entry: T,
    ) -> Result<Resource<T>, ResourceTableError>;

    fn push_child_resource<T: HostResource, U: 'static>(
        &mut self,
        entry: T,
        parent: &Resource<U>,
    ) -> Result<Resource<T>, ResourceTableError>;

    fn push_internal<T: InternalResource>(
        &mut self,
        entry: T,
    ) -> Result<Resource<T>, ResourceTableError>;
}

impl PushResource for ResourceTable {
    #[allow(clippy::disallowed_methods)]
    fn push_resource<T: HostResource>(
        &mut self,
        entry: T,
    ) -> Result<Resource<T>, ResourceTableError> {
        self.push(entry)
    }

    #[allow(clippy::disallowed_methods)]
    fn push_child_resource<T: HostResource, U: 'static>(
        &mut self,
        entry: T,
        parent: &Resource<U>,
    ) -> Result<Resource<T>, ResourceTableError> {
        self.push_child(entry, parent)
    }

    #[allow(clippy::disallowed_methods)]
    fn push_internal<T: InternalResource>(
        &mut self,
        entry: T,
    ) -> Result<Resource<T>, ResourceTableError> {
        self.push(entry)
    }
}

/// Implements [`HostResource`] for the types that the recipes of a module recreate, and lists
/// them in its `host_resource_types`, which a test checks against [`super::recipes::recipes`].
/// `Stored as Guest` declares a type that the table stores under the resource type `Guest` of
/// the guest's handles.
macro_rules! host_resources {
    ($($ty:ty $(as $guest:ty)?),* $(,)?) => {
        $(impl $crate::durable_host::runtime_image::resources::HostResource for $ty {})*

        #[cfg(test)]
        pub(crate) fn host_resource_types() -> Vec<(wasmtime::component::ResourceType, &'static str)> {
            vec![$(($crate::durable_host::runtime_image::resources::host_resources!(@guest $ty $(as $guest)?), stringify!($ty))),*]
        }
    };
    (@guest $ty:ty) => { wasmtime::component::ResourceType::host::<$ty>() };
    (@guest $ty:ty as $guest:ty) => { wasmtime::component::ResourceType::host::<$guest>() };
}

pub(crate) use host_resources;

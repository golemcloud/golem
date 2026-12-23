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
//! [`PushResource`], which takes only a [`HostResource`]. The markers are sealed: the one list in
//! this module implements them, names the RDBMS engines, and registers the recipe modules, and a
//! test checks that [`super::recipes::recipes`] has exactly one recipe for each listed host type
//! and none for another type. A clippy rule forbids `ResourceTable::push` and
//! `ResourceTable::push_child` elsewhere, so a new resource type without a recipe fails the
//! build.

use crate::durable_host::rdbms::drop::PendingTransactionDrop;
use crate::durable_host::rdbms::{RdbmsConnection, RdbmsResultStreamEntry, RdbmsTransactionEntry};
use crate::durable_host::runtime_image::recipes::Recipe;
use crate::workerctx::WorkerCtx;
use wasmtime::component::{Resource, ResourceTable, ResourceTableError};

mod sealed {
    pub trait Host {}
    pub trait Internal {}
    pub trait Engine {}
}

/// A host resource type that has a recipe in [`super::recipes::recipes`].
pub trait HostResource: sealed::Host + Send + 'static {}

impl<T: sealed::Host + Send + 'static> HostResource for T {}

/// An entry that the executor keeps in the resource table but never gives a guest a handle of,
/// such as the deadline that a clock pollable waits on. An image holds no handle of it, so it
/// needs no recipe: the recipe of the resource that uses it makes it again.
pub trait InternalResource: sealed::Internal + Send + 'static {}

impl<T: sealed::Internal + Send + 'static> InternalResource for T {}

/// An RDBMS engine whose resource types the list holds. `RdbmsType` requires it, so the RDBMS
/// resources of an engine that the list does not name cannot enter the resource table.
pub trait RdbmsEngine: sealed::Engine {}

impl<T: sealed::Engine> RdbmsEngine for T {}

/// Implements the sealed markers for the listed types, registers the recipe modules, and gives
/// the test the listed host types. `Stored as Guest` declares a type that the table stores under
/// the resource type `Guest` of the guest's handles. The RDBMS types hold an engine parameter and
/// are listed once for each engine.
macro_rules! resource_list {
    (
        recipes: [$($add:path),* $(,)?],
        host: [$($ty:ty $(as $guest:ty)?),* $(,)?],
        engines: $engines:tt,
        engine_host: [$($generic:ident),* $(,)?],
        engine_internal: [$($generic_internal:ident),* $(,)?],
        internal: [$($internal:ty),* $(,)?] $(,)?
    ) => {
        $(impl sealed::Host for $ty {})*
        $(impl<E: crate::services::rdbms::RdbmsType + 'static> sealed::Host for $generic<E> {})*
        $(impl<E: crate::services::rdbms::RdbmsType + 'static> sealed::Internal
            for $generic_internal<E> {})*
        $(impl sealed::Internal for $internal {})*
        resource_list!(@engines $engines);

        /// Registers the recipes of every listed module.
        pub(crate) fn register<Ctx: WorkerCtx>(recipes: &mut Vec<Box<dyn Recipe<Ctx>>>) {
            $($add(recipes);)*
        }

        /// The resource types of the listed host types, each with its name.
        #[cfg(test)]
        pub(crate) fn host_resource_types() -> Vec<(wasmtime::component::ResourceType, String)> {
            #[allow(unused_mut)]
            let mut types = vec![$(
                (resource_list!(@guest $ty $(as $guest)?), stringify!($ty).to_string())
            ),*];
            $(resource_list!(@per_engine types $generic $engines);)*
            types
        }
    };
    (@engines [$($engine:ty),* $(,)?]) => {
        $(impl sealed::Engine for $engine {})*
    };
    (@per_engine $types:ident $generic:ident [$($engine:ty),* $(,)?]) => {
        $($types.push((
            wasmtime::component::ResourceType::host::<$generic<$engine>>(),
            format!("{}<{}>", stringify!($generic), stringify!($engine)),
        ));)*
    };
    (@guest $ty:ty) => { wasmtime::component::ResourceType::host::<$ty>() };
    (@guest $ty:ty as $guest:ty) => { wasmtime::component::ResourceType::host::<$guest>() };
}

resource_list! {
    recipes: [
        crate::durable_host::blobstore::recipe::add,
        crate::durable_host::cli::recipe::add,
        crate::durable_host::durability::recipe::add,
        crate::durable_host::external_durable_stream::recipe::add,
        crate::durable_host::golem::recipe::add,
        crate::durable_host::io::recipe::add,
        crate::durable_host::keyvalue::recipe::add,
        crate::durable_host::sockets::recipe::add,
        crate::durable_host::p3::http::recipe::add,
        crate::durable_host::p3::sockets::recipe::add,
        crate::durable_host::permissions::recipe::add,
        crate::durable_host::quota::recipe::add,
        crate::durable_host::rdbms::recipe::add,
        crate::durable_host::rpc::recipe::add,
        crate::durable_host::schema_value_stream::add_recipes,
        crate::durable_host::secrets::recipe::add,
        crate::durable_host::tool::recipe::add,
        crate::durable_host::websocket::recipe::add,
        crate::wasi_filesystem::recipe::add,
    ],
    host: [
        crate::durable_host::blobstore::types::ContainerEntry,
        crate::durable_host::blobstore::types::IncomingValueEntry,
        crate::durable_host::blobstore::types::OutgoingValueEntry,
        wasmtime_wasi::p2::bindings::cli::terminal_input::TerminalInput,
        wasmtime_wasi::p2::bindings::cli::terminal_output::TerminalOutput,
        wasmtime_wasi::p3::cli::TerminalInput,
        wasmtime_wasi::p3::cli::TerminalOutput,
        crate::durable_host::durability::custom::LiveCustomDurableInvocation,
        crate::durable_host::durability::custom::CustomInvocationContextSnapshot,
        crate::durable_host::external_durable_stream::DurableStreamReaderEntry,
        crate::durable_host::external_durable_stream::DurableStreamWriterEntry,
        crate::durable_host::golem::v1x::GetOplogReader,
        crate::durable_host::golem::v1x::SearchOplogReader,
        crate::durable_host::golem::v1x::GetAgentsEntry,
        crate::durable_host::golem::v1x::GetPromiseResultEntry,
        crate::durable_host::golem::retry_scope::RetryPolicyScopeEntry,
        crate::durable_host::golem::invocation_context_api::SpanEntry,
        crate::durable_host::golem::invocation_context_api::InvocationContextEntry,
        wasmtime_wasi::p2::bindings::io::streams::InputStream,
        wasmtime_wasi::p2::bindings::io::streams::OutputStream,
        wasmtime_wasi::p2::bindings::io::poll::Pollable,
        wasmtime_wasi::p2::bindings::io::error::Error,
        crate::durable_host::keyvalue::types::BucketEntry,
        crate::durable_host::keyvalue::types::IncomingValueEntry,
        crate::durable_host::keyvalue::types::OutgoingValueEntry,
        crate::durable_host::keyvalue::error::ErrorEntry,
        crate::durable_host::keyvalue::caching::CacheFutureGetResultEntry,
        crate::durable_host::keyvalue::caching::CacheFutureExistsResultEntry,
        crate::durable_host::keyvalue::caching::CacheFutureGetOrSetResultEntry,
        crate::durable_host::keyvalue::caching::CacheFutureResultEntry,
        crate::durable_host::keyvalue::caching::CacheVacancyEntry,
        wasmtime_wasi_http::FieldMap,
        wasmtime_wasi_http::p3::MaybeMutable<wasmtime_wasi_http::RequestOptions>,
        wasmtime_wasi_http::p3::Request,
        wasmtime_wasi_http::p3::Response,
        wasmtime_wasi::sockets::TcpSocket,
        wasmtime_wasi::sockets::UdpSocket,
        golem_schema::schema::wit::PermissionCardHandleRep,
        crate::durable_host::quota::types::ReservationEntry,
        golem_schema::schema::wit::QuotaTokenHandleRep,
        crate::durable_host::rdbms::postgres::LazyDbValueEntry,
        crate::durable_host::rdbms::postgres::LazyDbColumnTypeEntry,
        crate::durable_host::rpc::WasmRpcEntry,
        crate::durable_host::rpc::InvocationEntry,
        golem_schema::schema::SchemaValueStreamHandleRep,
        golem_schema::schema::wit::SecretHandleRep,
        wasmtime_wasi::p2::bindings::sockets::network::Network,
        wasmtime_wasi::p2::bindings::sockets::tcp::TcpSocket,
        wasmtime_wasi::p2::bindings::sockets::udp::UdpSocket,
        crate::durable_host::sockets::udp::DurableIncomingDatagramStream
            as wasmtime_wasi::p2::bindings::sockets::udp::IncomingDatagramStream,
        crate::durable_host::sockets::udp::DurableOutgoingDatagramStream
            as wasmtime_wasi::p2::bindings::sockets::udp::OutgoingDatagramStream,
        wasmtime_wasi::p2::bindings::sockets::ip_name_lookup::ResolveAddressStream,
        crate::durable_host::tool::ToolRpcEntry,
        crate::durable_host::tool::ToolStdinWriterEntry,
        crate::durable_host::tool::ToolStdinEntry,
        crate::durable_host::tool::ToolStdinClosedEntry,
        crate::durable_host::tool::ToolOutputEntry,
        crate::durable_host::tool::ToolOutputWriterEntry,
        crate::durable_host::tool::UnderlyingToolEntry,
        crate::durable_host::tool::UnderlyingInvokeResultEntry,
        crate::durable_host::websocket::client::WebSocketConnectionEntry,
        crate::wasi_filesystem::AgentDescriptor
            as wasmtime_wasi::p2::bindings::filesystem::types::Descriptor,
        wasmtime_wasi::p2::bindings::filesystem::types::DirectoryEntryStream,
    ],
    engines: [
        crate::services::rdbms::postgres::PostgresType,
        crate::services::rdbms::mysql::MysqlType,
        crate::services::rdbms::ignite::IgniteType,
    ],
    engine_host: [RdbmsConnection, RdbmsTransactionEntry, RdbmsResultStreamEntry],
    engine_internal: [PendingTransactionDrop],
    internal: [
        crate::durable_host::clocks::monotonic_clock::TimerDeadline,
        wasmtime_wasi::p2::bindings::sockets::udp::IncomingDatagramStream,
        wasmtime_wasi::p2::bindings::sockets::udp::OutgoingDatagramStream,
    ],
}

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

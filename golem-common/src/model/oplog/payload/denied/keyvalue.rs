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

super::denied_with_message! {
    kv_get => HostResponseKVGet,
    kv_unit => HostResponseKVUnit,
    kv_delete => HostResponseKVDelete,
    kv_get_many => HostResponseKVGetMany,
    kv_keys => HostResponseKVKeys,
}

pub fn eventual_get<R>(request: &R, message: &str) -> super::super::HostResponseKVGet {
    kv_get(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_get_many<R>(request: &R, message: &str) -> super::super::HostResponseKVGetMany {
    kv_get_many(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_get_keys<R>(request: &R, message: &str) -> super::super::HostResponseKVKeys {
    kv_keys(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_set<R>(request: &R, message: &str) -> super::super::HostResponseKVUnit {
    kv_unit(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_set_many<R>(request: &R, message: &str) -> super::super::HostResponseKVUnit {
    kv_unit(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_delete_many<R>(request: &R, message: &str) -> super::super::HostResponseKVUnit {
    kv_unit(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_delete<R>(request: &R, message: &str) -> super::super::HostResponseKVUnit {
    kv_unit(request, &format!("key-value permission denied: {message}"))
}

pub fn eventual_exists<R>(request: &R, message: &str) -> super::super::HostResponseKVDelete {
    kv_delete(request, &format!("key-value permission denied: {message}"))
}

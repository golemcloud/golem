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

use super::*;

impl<Adapter: SandboxFilesystemAdapter> FilesystemGenerationHandle<Adapter> {
    /// The view of the tool invocation that uses the handle.
    pub(crate) fn tool_view(&self) -> Option<&Arc<ToolView>> {
        self.tool_view.as_ref()
    }

    /// Takes the view of the tool invocation `invocation`, if the invocation got one. After its
    /// end, the caller removes the private directories of the view.
    pub(crate) fn take_tool_view(&self, invocation: &EntityInvocationId) -> Option<Arc<ToolView>> {
        self.generation
            .upgrade()?
            .tool_views
            .lock()
            .unwrap()
            .remove(invocation)
    }
}

/// Makes the view of the tool invocation `invocation`, and opens its root directory. This creates
/// nothing on disk.
///
/// Returns the handle for the filesystem calls of the invocation, and the opened root.
/// `sees_agent_files` tells whether the view shows the files of the agent beside the private
/// directories of the invocation.
pub(crate) fn open_tool_view<Adapter: SandboxFilesystemAdapter>(
    generation_handle: FilesystemGenerationHandle<Adapter>,
    invocation: EntityInvocationId,
    tool: String,
    sees_agent_files: bool,
) -> Result<FilesystemCall<(FilesystemGenerationHandle<Adapter>, OpenNode)>, AccessError> {
    let generation = admit(&generation_handle)?;
    let lease = generation_handle.lease_call(&generation.registry, CallEffect::Read)?;
    let node_invocation = lease.invocation.as_ref().map(InvocationLease::retain);
    Ok(FilesystemCall::new(lease, async move {
        let (view, root) = {
            let sandbox = generation.sandbox.read().await;
            let sandbox = sandbox.as_ref().ok_or(Error::RuntimeInvalidated)?;
            let view = sandbox.tool_view(&tool, sees_agent_files);
            let root = sandbox
                .tool_view_root(Arc::clone(&view))
                .map_err(|source| classify_query_error(&generation, source))?;
            (view, root)
        };
        generation
            .tool_views
            .lock()
            .unwrap()
            .insert(invocation, Arc::clone(&view));
        let mut root = generation
            .register_opened(SandboxHandle::Directory(root), AccessMode::ReadWrite)
            .await?
            .node;
        root.retain_invocation(node_invocation);
        let generation_handle = FilesystemGenerationHandle {
            tool_view: Some(view),
            ..generation_handle
        };
        Ok((generation_handle, root))
    }))
}

/// Removes the private directories of `view`, whose invocation ended.
///
/// These directories are not a part of the tree, so the call counts no change. A failure can leave
/// them on disk, where they count against the quota of the agent. A replay that removes them has
/// more space, so a failure invalidates the generation: no later effect runs with this quota, and
/// the recovery starts with a new filesystem.
pub(crate) fn remove_private_directories<Adapter: SandboxFilesystemAdapter>(
    generation_handle: &FilesystemGenerationHandle<Adapter>,
    view: Arc<ToolView>,
) -> Result<FilesystemCall<()>, AccessError> {
    let generation = admit(generation_handle)?;
    let lease = generation_handle.lease_call(&generation.registry, CallEffect::Read)?;
    Ok(FilesystemCall::new(lease, async move {
        let sandbox = generation.sandbox.read().await;
        let sandbox = sandbox.as_ref().ok_or(Error::RuntimeInvalidated)?;
        sandbox
            .remove_private_directories(view)
            .await
            .map_err(|source| {
                generation.invalidate();
                Error::Sandbox(source)
            })
    }))
}

#[cfg(test)]
mod tests;

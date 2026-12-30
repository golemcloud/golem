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

use super::super::tests::native_resident;
use super::super::{delete, resident_generation_handle, seal, tree_mark};
use super::*;
use golem_common::model::entity::{AgentEntity, OwnedAgentEntityId};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::tool::ToolName;
use std::time::{Duration, SystemTime};
use test_r::{test, timeout};

fn invocation(start: u64) -> EntityInvocationId {
    let owner = OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id("tool-view"));
    let entity = AgentEntity::Tool(ToolName::try_from("shell").unwrap());
    EntityInvocationId::new(
        OwnedAgentEntityId { owner, entity },
        OplogIndex::from_u64(start),
    )
    .unwrap()
}

const WRITE: OpenOptions = OpenOptions::File {
    access: AccessMode::ReadWrite,
    disposition: FileDisposition::CreateOrTruncate,
    follow: Follow::Yes,
};

/// Opens the file at `target`, writes, resizes and sets its time through the descriptor.
async fn change_file(handle: &FilesystemGenerationHandle, target: PathTarget) {
    let node = open(handle, target, WRITE).unwrap().await.unwrap().node;
    let OpenNode::File(file) = &node else {
        panic!("a file open gave a directory")
    };
    write(
        handle,
        file,
        WritePlacement::At(0),
        Bytes::from_static(b"contents"),
    )
    .unwrap()
    .await
    .unwrap();
    let keep = TimeChanges {
        accessed: TimeChange::Keep,
        modified: TimeChange::Keep,
    };
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    for changes in [
        AttributeChanges::File {
            size: 3,
            times: keep,
        },
        AttributeChanges::Times(TimeChanges {
            modified: TimeChange::Set(past),
            ..keep
        }),
    ] {
        set_attributes(handle, Target::Open(&node), changes)
            .unwrap()
            .await
            .unwrap();
    }
    close(node).await.unwrap();
}

/// The snapshots compare the change count of the tree, and scratch is not a part of the tree.
#[test]
#[timeout("30s")]
async fn only_changes_outside_scratch_count_as_changes_of_the_tree() {
    let parent = tempfile::tempdir().unwrap();
    let (resident, root) = native_resident(parent.path()).await;
    let invocation = invocation(2);
    let (handle, preopen) = open_tool_view(
        resident_generation_handle(&resident),
        invocation.clone(),
        "shell".to_string(),
        true,
    )
    .unwrap()
    .await
    .unwrap();
    let OpenNode::Directory(directory) = &preopen else {
        panic!("the root of a view is a directory")
    };
    let agent = |path: &str| PathTarget::at(directory, path);
    let scratch = |path: &str| agent(path).confined_to_scratch();
    let before = tree_mark(&resident);

    change_file(&handle, scratch("tmp/shell/file")).await;
    for edit in [
        NamespaceEdit::Insert {
            destination: scratch("tmp/shell/below"),
            object: NewObject::Directory,
        },
        NamespaceEdit::Link {
            source: scratch("tmp/shell/file"),
            destination: scratch("tmp/shell/linked"),
        },
        NamespaceEdit::Move {
            source: scratch("tmp/shell/file"),
            destination: scratch("tmp/shell/below/file"),
        },
        NamespaceEdit::Remove {
            target: scratch("tmp/shell/linked"),
            expected: ObjectKind::File,
        },
    ] {
        edit_namespace(&handle, edit).unwrap().await.unwrap();
    }
    assert_eq!(tree_mark(&resident), before);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);

    let view = handle.take_tool_view(&invocation).unwrap();
    assert!(handle.take_tool_view(&invocation).is_none());
    remove_private_directories(&handle, view)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(tree_mark(&resident), before);
    let invocations = root.parent().unwrap().join("invocations");
    assert_eq!(std::fs::read_dir(invocations).unwrap().count(), 0);

    let mut last = before;
    let mut assert_changed = |what: &str| {
        let mark = tree_mark(&resident);
        assert_ne!(mark, last, "{what}");
        last = mark;
    };
    change_file(&handle, agent("file")).await;
    assert_changed("a write outside scratch");
    edit_namespace(
        &handle,
        NamespaceEdit::Insert {
            destination: agent("tmp"),
            object: NewObject::Directory,
        },
    )
    .unwrap()
    .await
    .unwrap_err();
    // Without the confinement the path could lead to a file of the agent.
    change_file(&handle, agent("tmp/shell/file")).await;
    assert_changed("a write by a path that can leave scratch");

    close(preopen).await.unwrap();
    delete(seal(resident)).await.unwrap();
}

/// A refused operation is an error for the tool, and the filesystem of the agent stays usable.
#[test]
#[timeout("30s")]
async fn a_refused_change_leaves_the_filesystem_usable() {
    let parent = tempfile::tempdir().unwrap();
    let (resident, _) = native_resident(parent.path()).await;
    let agent_handle = resident_generation_handle(&resident);
    let (handle, preopen) = open_tool_view(
        agent_handle.clone(),
        invocation(2),
        "shell".to_string(),
        true,
    )
    .unwrap()
    .await
    .unwrap();
    let OpenNode::Directory(directory) = &preopen else {
        panic!("the root of a view is a directory")
    };
    let at = |path: &str| PathTarget::at(directory, path);
    change_file(&handle, at("tmp/shell/file")).await;

    assert!(
        open(&handle, at("etc/shell/file"), WRITE)
            .unwrap()
            .await
            .is_err()
    );
    for edit in [
        NamespaceEdit::Remove {
            target: at("tmp/shell"),
            expected: ObjectKind::Directory,
        },
        NamespaceEdit::Move {
            source: at("tmp/shell/file"),
            destination: at("file"),
        },
        NamespaceEdit::Insert {
            destination: at("mnt/shell/below"),
            object: NewObject::Directory,
        },
    ] {
        assert!(
            edit_namespace(&handle, edit.clone())
                .unwrap()
                .await
                .is_err(),
            "{edit:?}"
        );
    }
    change_file(
        &agent_handle,
        PathTarget::at_root(&agent_handle, "after").unwrap(),
    )
    .await;

    // The path names scratch, so it had no permission check, and the link leads out of it.
    let link = || at("tmp/shell/link").confined_to_scratch();
    edit_namespace(
        &handle,
        NamespaceEdit::Insert {
            destination: link(),
            object: NewObject::Symlink(SymlinkTarget("../../after".into())),
        },
    )
    .unwrap()
    .await
    .unwrap();
    let existing = OpenOptions::Existing {
        expected: ObjectKind::File,
        access: AccessMode::ReadWrite,
        follow: Follow::Yes,
    };
    assert!(open(&handle, link(), existing).unwrap().await.is_err());
    let times = AttributeChanges::Times(TimeChanges {
        accessed: TimeChange::Now,
        modified: TimeChange::Now,
    });
    assert!(
        set_attributes(&handle, Target::Path(&link(), Follow::Yes), times)
            .unwrap()
            .await
            .is_err()
    );
    change_file(
        &agent_handle,
        PathTarget::at_root(&agent_handle, "after").unwrap(),
    )
    .await;

    close(preopen).await.unwrap();
    delete(seal(resident)).await.unwrap();
}

/// The directories that stay on disk count against the quota, but a replay that removes them frees
/// that space. A later effect on this filesystem could thus have another result in the replay.
#[test]
#[timeout("30s")]
async fn a_failed_removal_makes_the_filesystem_unusable() {
    let parent = tempfile::tempdir().unwrap();
    let (resident, root) = native_resident(parent.path()).await;
    let agent_handle = resident_generation_handle(&resident);
    let invocation = invocation(2);
    let (handle, preopen) = open_tool_view(
        agent_handle.clone(),
        invocation.clone(),
        "shell".to_string(),
        true,
    )
    .unwrap()
    .await
    .unwrap();
    let OpenNode::Directory(directory) = &preopen else {
        panic!("the root of a view is a directory")
    };
    change_file(&handle, PathTarget::at(directory, "tmp/shell/file")).await;
    close(preopen).await.unwrap();

    // The removal of a directory fails on the file in its place.
    let invocations = root.parent().unwrap().join("invocations");
    let private = std::fs::read_dir(&invocations)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::rename(&private, invocations.join("kept")).unwrap();
    std::fs::write(&private, "").unwrap();

    let order = agent_handle.effect_order().await.unwrap();
    let mut waiting_effect = std::pin::pin!(agent_handle.effect_order());
    assert!(futures::poll!(&mut waiting_effect).is_pending());
    let view = agent_handle.take_tool_view(&invocation).unwrap();
    let removed = remove_private_directories(&agent_handle, view)
        .unwrap()
        .await;
    drop(order);
    assert!(matches!(removed, Err(Error::Sandbox(_))), "{removed:?}");
    assert!(matches!(waiting_effect.await, Err(AccessError::Revoked)));
    let later = open(
        &agent_handle,
        PathTarget::at_root(&agent_handle, "after").unwrap(),
        WRITE,
    );
    assert!(matches!(later, Err(AccessError::Revoked)));

    delete(seal(resident)).await.unwrap();
}

#[test]
#[timeout("30s")]
async fn a_tool_without_the_files_of_the_agent_can_open_only_scratch_for_changes() {
    let parent = tempfile::tempdir().unwrap();
    let (resident, _) = native_resident(parent.path()).await;
    let (handle, preopen) = open_tool_view(
        resident_generation_handle(&resident),
        invocation(2),
        "shell".to_string(),
        false,
    )
    .unwrap()
    .await
    .unwrap();
    let OpenNode::Directory(directory) = &preopen else {
        panic!("the root of a view is a directory")
    };
    let for_changes = OpenOptions::Existing {
        expected: ObjectKind::Directory,
        access: AccessMode::ReadWrite,
        follow: Follow::Yes,
    };

    let scratch = open(&handle, PathTarget::at(directory, "tmp/shell"), for_changes)
        .unwrap()
        .await
        .unwrap()
        .node;
    let OpenNode::Directory(opened) = &scratch else {
        panic!("a directory open gave a file")
    };
    change_file(&handle, PathTarget::at(opened, "file")).await;
    close(scratch).await.unwrap();

    for path in [
        ".",
        "tmp",
        "tmp/shell/..",
        "etc",
        "etc/shell",
        "mnt",
        "mnt/shell",
    ] {
        let refused = open(&handle, PathTarget::at(directory, path), for_changes)
            .unwrap()
            .await
            .map(|_| ());
        assert!(
            matches!(refused, Err(Error::Access(AccessError::ReadOnly))),
            "{path}: {refused:?}"
        );
    }

    close(preopen).await.unwrap();
    delete(seal(resident)).await.unwrap();
}

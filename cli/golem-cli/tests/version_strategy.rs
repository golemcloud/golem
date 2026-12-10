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

use golem_cli::command_handler::version_strategy::{
    AppVersionError, ResolvedAppVersionSource, ResolvedGitMode, ResolvedGitVersionSource,
    compute_version,
};
use std::path::Path;
use std::process::Command;
use test_r::test;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

fn init_repo(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
}

fn commit_file(dir: &Path, name: &str, contents: &str) {
    std::fs::write(dir.join(name), contents).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "commit"]);
}

fn resolved_tag(
    tag_pattern: &str,
    commit_info: bool,
    hash_fallback: bool,
    allow_dirty: bool,
    static_fallback: Option<&str>,
) -> ResolvedAppVersionSource {
    ResolvedAppVersionSource::Git(ResolvedGitVersionSource {
        mode: ResolvedGitMode::Tag {
            tag_pattern: tag_pattern.to_string(),
            commit_info,
            hash_fallback,
        },
        allow_dirty,
        static_fallback: static_fallback.map(str::to_string),
    })
}

fn resolved_hash(allow_dirty: bool, static_fallback: Option<&str>) -> ResolvedAppVersionSource {
    ResolvedAppVersionSource::Git(ResolvedGitVersionSource {
        mode: ResolvedGitMode::Hash,
        allow_dirty,
        static_fallback: static_fallback.map(str::to_string),
    })
}

/// Tag mode with defaults (all tags, commitInfo on, no hashFallback).
fn git_source(allow_dirty: bool, static_fallback: Option<&str>) -> ResolvedAppVersionSource {
    resolved_tag("*", true, false, allow_dirty, static_fallback)
}

#[test]
async fn git_clean_tagged_uses_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);

    let result = compute_version(&git_source(false, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "v1.0.0");
}

#[test]
async fn git_no_tag_uses_fallback() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");

    let result = compute_version(&git_source(false, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "0.0.0");
}

#[test]
async fn git_no_tag_without_fallback_errors() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");

    let result = compute_version(&git_source(false, None), dir.path()).await;
    assert!(matches!(result, Err(AppVersionError::NoGitTag)));
}

#[test]
async fn git_dirty_deny_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);
    std::fs::write(dir.path().join("a.txt"), "changed").unwrap();

    let result = compute_version(&git_source(false, Some("0.0.0")), dir.path()).await;
    assert!(matches!(result, Err(AppVersionError::WorkingTreeDirty)));
}

#[test]
async fn git_dirty_allow_appends_marker() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);
    std::fs::write(dir.path().join("a.txt"), "changed").unwrap();

    let result = compute_version(&git_source(true, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "v1.0.0-dirty");
}

#[test]
async fn git_untracked_file_is_not_dirty() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);
    std::fs::write(dir.path().join("untracked.txt"), "scratch").unwrap();

    let result = compute_version(&git_source(false, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "v1.0.0");
}

#[test]
async fn git_no_commits_without_fallback_errors() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let result = compute_version(&git_source(false, None), dir.path()).await;
    assert!(matches!(result, Err(AppVersionError::NoCommits)));
}

#[test]
async fn git_no_commits_with_fallback_uses_it() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let result = compute_version(&git_source(false, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "0.0.0");
}

#[test]
async fn git_hash_no_commits_errors() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());

    let result = compute_version(&resolved_hash(false, None), dir.path()).await;
    assert!(matches!(result, Err(AppVersionError::NoCommits)));
}

#[test]
async fn not_a_git_repo_with_fallback_uses_it() {
    let dir = tempfile::tempdir().unwrap();
    let result = compute_version(&git_source(false, Some("0.0.0-dev")), dir.path())
        .await
        .unwrap();
    assert_eq!(result, "0.0.0-dev");
}

#[test]
async fn not_a_git_repo_without_fallback_errors() {
    let dir = tempfile::tempdir().unwrap();
    let result = compute_version(&git_source(false, None), dir.path()).await;
    assert!(matches!(result, Err(AppVersionError::NotAGitRepository(_))));
}

#[test]
async fn git_hash_only_ignores_tags() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);

    let result = compute_version(&resolved_hash(false, None), dir.path())
        .await
        .unwrap();
    assert_ne!(result, "v1.0.0");
    assert!(result.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
async fn git_commit_info_toggles_the_suffix() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "v1.0.0"]);
    commit_file(dir.path(), "b.txt", "world"); // one commit past the tag

    let with_info = compute_version(&git_source(false, Some("0.0.0")), dir.path())
        .await
        .unwrap();
    assert!(with_info.starts_with("v1.0.0-1-g"), "got {with_info}");

    let bare = compute_version(
        &resolved_tag("*", false, false, false, Some("0.0.0")),
        dir.path(),
    )
    .await
    .unwrap();
    assert_eq!(bare, "v1.0.0");
}

#[test]
async fn git_no_tag_hash_fallback_uses_hash() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");

    let result = compute_version(&resolved_tag("*", true, true, false, None), dir.path())
        .await
        .unwrap();
    assert!(result.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
async fn git_tag_pattern_filters_tags() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    commit_file(dir.path(), "a.txt", "hello");
    git(dir.path(), &["tag", "other-1"]);

    let result = compute_version(
        &resolved_tag("release-*", true, false, false, Some("0.0.0")),
        dir.path(),
    )
    .await
    .unwrap();
    assert_eq!(result, "0.0.0");
}

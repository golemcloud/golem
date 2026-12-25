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

//! The lifecycle of the data that an owner attaches to each invocation.
//!
//! The invocation loop owns which invocation runs and calls the hooks of [`InvocationData`]
//! through [`InvocationLifecycle`]. It never reads the data. The data's owner decides what the
//! data holds and what each hook does with it.

use std::ops::{Deref, DerefMut};

/// The hooks of the data that its owner attaches to an invocation.
pub trait InvocationData {
    /// What the owner derives from the invocation's acceptance, live or from the oplog.
    type Accepted;
    /// What the owner takes out of the data of the previous invocation when a new one starts, for
    /// the caller of the hook to release.
    type Replaced;

    /// A live invocation starts, before its first host call.
    fn on_start(&mut self, accepted: Self::Accepted) -> Self::Replaced;

    /// Replay restores an invocation from its recorded acceptance, before its first replayed host
    /// call.
    fn on_recovery(&mut self, accepted: Self::Accepted) -> Self::Replaced;

    /// The invocation reached its result, its failure or its cancellation. Its background work
    /// can still run.
    fn on_final_outcome(&mut self);

    /// The next invocation begins from the data of an invocation that ended.
    fn on_next_invocation(&mut self);

    /// The data of the invocation's copy in a fork: everything that the owner does not exclude
    /// from the copy.
    fn on_fork(&self) -> Self;
}

/// The data `D` of one invocation, with the point of the lifecycle the invocation reached.
///
/// A suspension or a crash calls no hook: the resident data goes away with the Store, and replay
/// restores it with [`Self::recover`]. Replay then passes the same export return or recorded
/// terminal as the live run, which ends the invocation again before any later call runs. A failure
/// that gives up only after the Store is gone calls no hook either: no data is left to end.
#[derive(Clone, Default)]
pub struct InvocationLifecycle<D> {
    data: D,
    ended: bool,
}

impl<D: InvocationData> InvocationLifecycle<D> {
    /// Starts a live invocation.
    pub fn start(&mut self, accepted: D::Accepted) -> D::Replaced {
        self.ended = false;
        self.data.on_start(accepted)
    }

    /// Restores a replayed invocation from its recorded acceptance.
    pub fn recover(&mut self, accepted: D::Accepted) -> D::Replaced {
        self.ended = false;
        self.data.on_recovery(accepted)
    }

    /// Records that the invocation reached its final outcome. Returns whether this call was the
    /// first to do so.
    pub fn reach_final_outcome(&mut self) -> bool {
        if self.ended {
            return false;
        }
        self.ended = true;
        self.data.on_final_outcome();
        true
    }

    /// Prepares the data for the next invocation, which begins from the data of the invocation
    /// that closed last. An invocation that replay already restored stays as it is.
    pub fn begin_next(&mut self) {
        if std::mem::take(&mut self.ended) {
            self.data.on_next_invocation();
        }
    }

    /// The state of the invocation's copy in a fork, at the same point of the lifecycle.
    pub fn fork(&self) -> Self {
        Self {
            data: self.data.on_fork(),
            ended: self.ended,
        }
    }
}

impl<D> Deref for InvocationLifecycle<D> {
    type Target = D;

    fn deref(&self) -> &D {
        &self.data
    }
}

impl<D> DerefMut for InvocationLifecycle<D> {
    fn deref_mut(&mut self) -> &mut D {
        &mut self.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[derive(Clone, Debug, PartialEq)]
    enum Hook {
        Start(&'static str),
        Recovery(&'static str),
        FinalOutcome,
        Next,
    }

    #[derive(Clone, Default)]
    struct Recorder {
        hooks: Vec<Hook>,
        copied: Option<&'static str>,
        not_copied: Option<&'static str>,
    }

    impl InvocationData for Recorder {
        type Accepted = &'static str;
        type Replaced = ();

        fn on_start(&mut self, accepted: &'static str) {
            self.hooks.push(Hook::Start(accepted));
        }

        fn on_recovery(&mut self, accepted: &'static str) {
            self.hooks.push(Hook::Recovery(accepted));
        }

        fn on_final_outcome(&mut self) {
            self.hooks.push(Hook::FinalOutcome);
        }

        fn on_next_invocation(&mut self) {
            self.hooks.push(Hook::Next);
        }

        fn on_fork(&self) -> Self {
            Self {
                not_copied: None,
                ..self.clone()
            }
        }
    }

    #[test]
    fn the_final_outcome_hook_runs_once_per_invocation() {
        let mut lifecycle = InvocationLifecycle::<Recorder>::default();
        lifecycle.begin_next();
        lifecycle.start("a");
        assert!(lifecycle.reach_final_outcome());
        // The end of the call follows the export's return of the same invocation.
        assert!(!lifecycle.reach_final_outcome());

        lifecycle.begin_next();
        lifecycle.start("b");
        assert!(lifecycle.reach_final_outcome());
        assert_eq!(
            lifecycle.hooks,
            [
                Hook::Start("a"),
                Hook::FinalOutcome,
                Hook::Next,
                Hook::Start("b"),
                Hook::FinalOutcome,
            ]
        );
    }

    #[test]
    fn recovery_replaces_the_start_and_survives_the_beginning_of_its_invocation() {
        let mut lifecycle = InvocationLifecycle::<Recorder>::default();
        // Replay restores an invocation before the loop begins its entry.
        lifecycle.recover("a");
        lifecycle.begin_next();
        assert_eq!(lifecycle.hooks, [Hook::Recovery("a")]);

        assert!(lifecycle.reach_final_outcome());
        lifecycle.recover("b");
        lifecycle.begin_next();
        assert!(
            lifecycle.reach_final_outcome(),
            "the end of the previous invocation must not count for the restored one"
        );
        assert_eq!(
            lifecycle.hooks,
            [
                Hook::Recovery("a"),
                Hook::FinalOutcome,
                Hook::Recovery("b"),
                Hook::FinalOutcome,
            ]
        );
    }

    #[test]
    fn a_fork_omits_what_the_owner_excludes_and_keeps_an_ended_invocation_ended() {
        let mut source = InvocationLifecycle::<Recorder>::default();
        source.start("a");
        source.copied = Some("wallet");
        source.not_copied = Some("attached card");

        let mut running = source.fork();
        assert_eq!(running.copied, Some("wallet"));
        assert_eq!(running.not_copied, None);
        assert!(running.reach_final_outcome());

        source.reach_final_outcome();
        assert_eq!(source.not_copied, Some("attached card"));
        assert!(!source.fork().reach_final_outcome());
    }
}

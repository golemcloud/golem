use super::super::claims::Candidates;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// Direct edges suffice: any transitive descendant has a first child which is itself
/// visible. Only the stall check needs the chain, and only from the current head.
#[derive(Debug)]
struct ScopeRecord {
    parent: Option<OplogIndex>,
    owner: Option<OplogIndex>,
    start: bool,
    observer: Option<OplogIndex>,
    terminal: Option<OplogIndex>,
    ordering_point: bool,
    hint: bool,
}

#[derive(Debug, Default)]
pub struct ClaimDelta {
    starts: BTreeMap<OplogIndex, RecordedStart>,
    deleted: BTreeMap<OplogIndex, RecordedStart>,
    pub replaced: HashMap<RecordedStart, OplogIndex>,
    scopes: BTreeMap<OplogIndex, ScopeRecord>,
    positional: Vec<(Option<OplogIndex>, OplogIndex)>,
    cancellations: BTreeSet<OplogIndex>,
    wallet: BTreeMap<OplogIndex, ReplayEvent>,
}

impl ClaimDelta {
    pub fn record(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
        deleted: bool,
        history: &mut ReplayHistory,
    ) -> Result<(), WorkerExecutorError> {
        if deleted {
            if let Some(start) = RecordedStart::of(entry) {
                self.deleted.insert(index, start);
            }
            if let Some(event) = commit::wallet_event(entry) {
                history.charge_evidence(index, entry)?;
                self.wallet.insert(index, event);
            }
            return Ok(());
        }
        let start = matches!(entry, OplogEntry::Start { .. });
        if let Some(identity) = RecordedStart::of(entry) {
            self.starts.insert(index, identity);
        }
        if matches!(entry, OplogEntry::InvocationCancelDelivered { .. }) {
            self.cancellations.insert(index);
        }
        let terminal = terminal_start_index(entry);
        if !entry.is_hint() && !CursorTx::is_retainable_start(entry) && terminal.is_none() {
            match entry.entity_attribution() {
                EntityAttribution::Unattributed => self.positional.push((None, index)),
                EntityAttribution::EntityBody(owner) => self.positional.push((Some(owner), index)),
                EntityAttribution::Agent => {}
            }
        }
        let parent = OplogScopeProjection::direct_parent(entry).filter(|p| *p < index);
        if start || parent.is_some() {
            self.scopes.insert(
                index,
                ScopeRecord {
                    parent,
                    owner: scope_entry_owner(index, entry),
                    start,
                    terminal,
                    observer: match entry {
                        OplogEntry::Start {
                            observational_owner,
                            ..
                        } => *observational_owner,
                        _ => None,
                    },
                    ordering_point: matches!(entry, OplogEntry::FilesystemOrderingPoint { .. }),
                    hint: is_auto_skippable_hint(entry),
                },
            );
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct ClaimFacts {
    pub revision: u64,
    pub ahead: Candidates,
    pub deleted: Candidates,
    pub starts: BTreeMap<OplogIndex, RecordedStart>,
    deleted_starts: BTreeMap<OplogIndex, RecordedStart>,
    scopes: BTreeMap<OplogIndex, ScopeRecord>,
    children: HashMap<OplogIndex, BTreeSet<OplogIndex>>,
    positional: HashMap<Option<OplogIndex>, BTreeSet<OplogIndex>>,
    pub cancellations: BTreeSet<OplogIndex>,
    pub invocation_terminals: HashMap<golem_common::model::InvocationId, BTreeSet<OplogIndex>>,
    pub observations: BTreeSet<OplogIndex>,
    observations_by_parent: HashMap<OplogIndex, BTreeSet<OplogIndex>>,
    pub wallet: BTreeMap<OplogIndex, ReplayEvent>,
}

impl ClaimFacts {
    pub fn extend(
        &mut self,
        delta: ClaimDelta,
        boundaries: &InvocationBoundaries,
        streams: &StreamObservationPositions,
        skipped: &DeletedRegions,
        inert: &HashMap<OplogIndex, OplogIndex>,
        reservations: &ReplayStarts,
    ) {
        self.revision += 1;
        for (&index, boundary) in boundaries {
            if matches!(
                boundary.kind,
                BoundaryKind::Finished | BoundaryKind::LocalFailure
            ) {
                self.invocation_terminals
                    .entry(boundary.invocation_id)
                    .or_default()
                    .insert(index);
            }
        }
        for (index, start) in delta.starts {
            if !reservations.is_claimed_ahead(&index) {
                self.ahead.insert(index, start.clone());
            }
            self.starts.insert(index, start);
        }
        for (index, start) in delta.deleted.into_iter().chain(
            delta
                .replaced
                .into_iter()
                .map(|(start, index)| (index, start)),
        ) {
            self.deleted.insert(index, start.clone());
            self.deleted_starts.insert(index, start);
        }
        for (index, record) in delta.scopes {
            if let Some(parent) = record.parent {
                self.children.entry(parent).or_default().insert(index);
            }
            self.scopes.insert(index, record);
        }
        for (owner, index) in delta.positional {
            self.positional.entry(owner).or_default().insert(index);
        }
        for (&index, owner) in streams {
            if let Some(parent) = owner.parent {
                self.children.entry(parent).or_default().insert(index);
                if skipped.is_in_deleted_region(parent) || inert.contains_key(&parent) {
                    continue;
                }
                self.observations_by_parent
                    .entry(parent)
                    .or_default()
                    .insert(index);
            }
            self.observations.insert(index);
        }
        self.cancellations.extend(delta.cancellations);
        self.wallet.extend(delta.wallet);
    }

    pub fn truncate(&mut self, target: OplogIndex) {
        self.revision += 1;
        let from = target.next();
        for (index, start) in self.starts.split_off(&from) {
            self.ahead.remove(index, &start);
        }
        for (index, start) in self.deleted_starts.split_off(&from) {
            self.deleted.remove(index, &start);
        }
        self.scopes.split_off(&from);
        self.cancellations.split_off(&from);
        self.observations.split_off(&from);
        self.wallet.split_off(&from);
        let prune = |positions: &mut BTreeSet<OplogIndex>| {
            positions.split_off(&from);
            !positions.is_empty()
        };
        self.children.retain(|_, positions| prune(positions));
        self.invocation_terminals
            .retain(|_, positions| prune(positions));
        self.positional.retain(|_, positions| prune(positions));
        self.observations_by_parent
            .retain(|_, positions| prune(positions));
    }

    pub fn spend(&mut self, index: OplogIndex) {
        if let Some(start) = self.starts.get(&index) {
            self.ahead.remove(index, start);
        }
    }

    pub fn retire_consumed(&mut self) {
        // Retained calls carry their own identity. Deleted identities and the children
        // of incomplete scopes remain evidence for live repair.
        self.ahead = Candidates::default();
        self.starts.clear();
        for start in self.scopes.values().filter_map(|record| record.terminal) {
            self.children.remove(&start);
        }
        self.children.shrink_to_fit();
        self.scopes.clear();
        self.positional = HashMap::new();
        self.cancellations.clear();
        self.invocation_terminals = HashMap::new();
        self.observations.clear();
        self.observations_by_parent = HashMap::new();
    }

    /// The first `Start` below the parent of `claim` with the identity of `claim`, claimed or not.
    pub fn first_child(&self, claim: &StartClaim) -> Option<OplogIndex> {
        self.children
            .get(&claim.expected_parent_start_index()?)?
            .iter()
            .copied()
            .find(|index| {
                self.starts
                    .get(index)
                    .is_some_and(|start| claim.matches_recorded(start))
            })
    }

    pub fn has_descendant(&self, root: OplogIndex) -> bool {
        self.children.contains_key(&root)
    }

    pub fn has_positional(&self, owner: OplogIndex, from: OplogIndex, end: OplogIndex) -> bool {
        from < end
            && [None, Some(owner)].iter().any(|key| {
                self.positional
                    .get(key)
                    .is_some_and(|positions| positions.range(from..end).next().is_some())
            })
    }
}

impl CursorState {
    pub fn mark_inert(&mut self, member: OplogIndex, root: OplogIndex) {
        self.custom_subtrees.insert(member, root);
        if let Some(positions) = self.facts.observations_by_parent.remove(&member) {
            for index in positions {
                self.facts.observations.remove(&index);
            }
        }
    }

    /// The entry at `head` when it belongs to the scope of `root` and nothing can consume it.
    /// `active` holds the entity bodies that still run, and `held` tells whether the
    /// reconstruction of an entity is still held: its holder consumes the ordering points that
    /// follow the entity's terminal.
    pub fn stalled_at(
        &self,
        root: OplogIndex,
        head: OplogIndex,
        active: &HashSet<OplogIndex>,
        held: impl Fn(OplogIndex) -> bool,
    ) -> Option<OplogIndex> {
        let record = self.facts.scopes.get(&head)?;
        if head < root || (record.hint && !self.facts.observations.contains(&head)) {
            return None;
        }
        if record.ordering_point && record.owner.is_some_and(held) {
            return None;
        }
        if let Some(start) = record.terminal
            && (self.starts.owns_terminal(start, head)
                || self
                    .custom_subtrees
                    .get(&start)
                    .is_some_and(|r| *r != start)
                || (start == root && self.starts.is_awaited(root)))
        {
            return None;
        }
        if record.start
            && (self.starts.is_claimed_ahead(&head)
                || record
                    .observer
                    .into_iter()
                    .chain(record.parent)
                    .any(|p| self.custom_subtrees.contains_key(&p)))
        {
            return None;
        }
        if record
            .owner
            .is_some_and(|owner| owner != root && self.starts.is_awaited(owner))
        {
            return None;
        }
        let mut current = if record.start { head } else { record.parent? };
        while current != root {
            if current < root || active.contains(&current) {
                return None;
            }
            let ancestor = self.facts.scopes.get(&current)?;
            if !ancestor.start {
                return None;
            }
            current = ancestor.parent?;
        }
        Some(head)
    }
}

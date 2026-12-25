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

//! Containment: whether one grant or card is inside another, so that a derived card never
//! widens its source. Every comparison that the grant text cannot decide reads a [`Directory`]
//! of trusted facts, and a fact that the directory does not know never widens a grant.

use super::{
    AccountPattern, Bound, Card, CardId, Condition, EnvironmentPattern, Grant, InvocationRef,
    OwnerPattern, PairPart, PairPattern, ParseError, PrincipalPattern, Recipient, ResourcePattern,
};
use crate::base_model::account::AccountId;
use crate::base_model::account_path::AccountPath;
use crate::base_model::agent::AgentTypeName;
use crate::base_model::application::ApplicationName;
use crate::base_model::authority::{Class, EntityIdText, Verb};
use crate::base_model::caller::{GolemSubject, Pair};
use crate::base_model::card::ResourcePattern as Subsumes;
use crate::base_model::card::{
    FilesystemPathSegmentPattern, FilesystemResourcePattern, NetworkResourcePattern, PortPattern,
    host_pattern_subsumes,
};
use crate::base_model::environment::{EnvironmentId, EnvironmentName};
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, Timestamp};
use std::collections::{BTreeMap, HashSet};
use std::ops::RangeInclusive;
use std::time::Duration;

/// Trusted facts that containment reads and that the grant text does not hold. The answers
/// come from verified metadata, never from parsing an ID.
pub trait Directory {
    /// The issuer of this installation's Golem principals. Selectors match only principals of
    /// this issuer.
    fn golem_issuer(&self) -> &str;
    fn account_path(&self, account_id: &AccountId) -> Option<AccountPath>;
    fn environment(&self, environment_id: &EnvironmentId) -> Option<EnvironmentPlace>;
    fn agent(&self, agent_id: &AgentId) -> Option<AgentPlace>;
    /// The owner of an entity that a grant of `class` names by ID.
    fn entity_owner(&self, class: Class, entity: &EntityIdText) -> Option<EntityOwner>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvironmentPlace {
    pub account: AccountPath,
    pub application: ApplicationName,
    pub environment: EnvironmentName,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentPlace {
    pub environment: EnvironmentPlace,
    pub agent_type: AgentTypeName,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EntityOwner {
    Account(AccountPath),
    Environment(EnvironmentPlace),
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
    },
    Tool {
        place: EnvironmentPlace,
        tool_name: ToolName,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContainmentError {
    #[error("no source grant contains the derived grant {0}")]
    GrantNotContained(Box<Grant>),
    #[error("the derived grant {grant} does not keep the source exception {except}")]
    ExceptNotKept {
        grant: Box<Grant>,
        except: Box<Grant>,
    },
    #[error("the source card does not carry the token permission")]
    TokenPermissionNotHeld,
    #[error("the derived card drops a condition of its source")]
    ConditionNotKept,
    #[error("the derived card drops a lifetime bound of its source")]
    BoundNotKept,
    #[error("the derived card changes the confinement of its source")]
    ConfinementChanged,
    #[error("the derived card drops an ancestor of its source")]
    AncestorNotKept,
    #[error("the source card has ended")]
    SourceEnded,
    #[error("the lifetime is out of range")]
    LifetimeOutOfRange,
    #[error("a source network condition lists no network")]
    EmptySourceNetworks,
    #[error("the grant's recipient does not admit the principal")]
    NotAdmitted,
    #[error("a placeholder has no value for the principal")]
    PlaceholderHasNoValue,
    #[error("the principal has no exact recipient form")]
    NoExactRecipient,
    #[error("the grant records another lifetime of the principal's agent")]
    AgentLifetimeConflict,
    #[error("the grant for the principal would allow more than the grant")]
    NarrowingWidens,
    #[error(transparent)]
    Invalid(#[from] ParseError),
}

/// What a derivation asks for. The derived card always keeps its source's conditions, bounds,
/// confinement and ancestry; the request can only add to them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Derivation {
    pub grants: Vec<Grant>,
    pub except: Vec<Grant>,
    pub conditions: Vec<Condition>,
    pub bounds: Vec<Bound>,
    /// A time bound relative to issuance. It becomes an absolute bound when the card is issued.
    pub expires_in: Option<Duration>,
    pub token_permission: bool,
}

impl Card {
    /// Whether each time bound of this card has whole milliseconds, the precision that the
    /// stores keep for card times.
    pub fn has_whole_millisecond_time_bounds(&self) -> bool {
        self.bounds.iter().all(|bound| match bound {
            Bound::Time(end) => whole_milliseconds(*end) == *end,
            _ => true,
        })
    }

    /// Derives a card from this held card. Possession is enough: the deriving principal need
    /// not be admitted by the card's recipients. Each time bound that the request adds has
    /// whole milliseconds, as the stores keep card times.
    pub fn derive(
        &self,
        request: Derivation,
        id: CardId,
        now: Timestamp,
        directory: &dyn Directory,
    ) -> Result<Card, ContainmentError> {
        self.check_not_ended(now)?;
        let mut bounds = self.bounds.clone();
        let relative = request
            .expires_in
            .map(|duration| {
                iso8601_timestamp::Duration::try_from(duration)
                    .ok()
                    .and_then(|duration| now.0.checked_add(duration))
                    .map(|end| Bound::Time(Timestamp(end)))
                    .ok_or(ContainmentError::LifetimeOutOfRange)
            })
            .transpose()?;
        for bound in request.bounds.into_iter().chain(relative) {
            let bound = match bound {
                Bound::Time(end) => Bound::Time(whole_milliseconds(end)),
                other => other,
            };
            if !bounds.contains(&bound) {
                bounds.push(bound);
            }
        }
        let mut conditions = self.conditions.clone();
        for condition in request.conditions {
            if condition == Condition::SourceNetworks(Vec::new()) {
                return Err(ContainmentError::EmptySourceNetworks);
            }
            if !conditions.contains(&condition) {
                conditions.push(condition);
            }
        }
        let mut ancestors = self.ancestors.clone();
        ancestors.push(self.id.clone());
        let card = Card {
            id,
            ancestors,
            grants: request.grants,
            except: request.except,
            conditions,
            bounds,
            token_permission: request.token_permission,
            confinement: self.confinement.clone(),
            revoked_at: None,
        };
        self.contains(&card, directory)?;
        Ok(card)
    }

    /// The child that installing this card gives the principal with `pair`: each grant whose
    /// recipient admits the principal, with each owner placeholder replaced by the principal's
    /// value and the principal's exact form as recipient. Every exception is kept with each
    /// placeholder of its owner and its recipient replaced the same way, so the child answers
    /// the principal as this card does and holds no placeholder. A placeholder with no value for
    /// the principal refuses the child, also in an exception that removes nothing for it. This
    /// card does not change. A revoked card, or one whose time bound has ended, gives no child.
    pub fn narrow_for(
        &self,
        pair: &Pair,
        id: CardId,
        now: Timestamp,
        directory: &dyn Directory,
    ) -> Result<Card, ContainmentError> {
        self.check_not_ended(now)?;
        let holder = Holder::of_pair(pair, directory).ok_or(ContainmentError::NotAdmitted)?;
        let grants = self
            .grants
            .iter()
            .filter(|grant| recipient_admits(grant, &holder, directory))
            .map(|grant| narrow_for_holder(grant, &holder))
            .collect::<Result<Vec<_>, _>>()?;
        if grants.is_empty() {
            return Err(ContainmentError::NotAdmitted);
        }
        let except = self
            .except
            .iter()
            .map(|except| {
                let recipient = resolve_recipient(except.recipient(), &holder)
                    .ok_or(ContainmentError::PlaceholderHasNoValue)?;
                if &recipient == except.recipient()
                    && resolve_owner(except.owner(), &holder).as_ref() == Some(except.owner())
                {
                    return Ok(except.clone());
                }
                resolve_for_holder(except, &holder, recipient)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut ancestors = self.ancestors.clone();
        ancestors.push(self.id.clone());
        let card = Card {
            id,
            ancestors,
            grants,
            except,
            conditions: self.conditions.clone(),
            bounds: self.bounds.clone(),
            token_permission: self.token_permission,
            confinement: self.confinement.clone(),
            revoked_at: None,
        };
        self.contains(&card, directory)?;
        Ok(card)
    }

    /// The child that attaching this card to a call gives the callee principal with `callee`,
    /// for the callee's invocation `invocation`. The child keeps this card's grants, exceptions,
    /// conditions, bounds and token permission, or is the callee's narrowing when an owner or a
    /// recipient keeps a placeholder. It is bound to and confined to the callee's invocation.
    /// When this card is confined, the child is also bound to that lending invocation, so it
    /// ends no later than its lender. A revoked card, a card whose time bound has ended, or a
    /// card whose recipient does not admit the callee gives no child. This function sees no
    /// agent or invocation lifetime, no tombstone of an ancestor and no attributed invocation.
    /// The caller attaches only a card for which [`super::usable_here`] gives
    /// [`super::Usability::Usable`] for the lending invocation and whose ancestors carry no
    /// tombstone.
    pub fn attach(
        &self,
        callee: &Pair,
        invocation: InvocationRef,
        id: CardId,
        now: Timestamp,
        directory: &dyn Directory,
    ) -> Result<Card, ContainmentError> {
        self.check_not_ended(now)?;
        let holder = Holder::of_pair(callee, directory).ok_or(ContainmentError::NotAdmitted)?;
        let keeps_placeholder = self.grants.iter().chain(&self.except).any(|grant| {
            resolve_owner(grant.owner(), &holder).as_ref() != Some(grant.owner())
                || resolve_recipient(grant.recipient(), &holder).as_ref() != Some(grant.recipient())
        });
        let mut child = if keeps_placeholder {
            self.narrow_for(callee, id, now, directory)?
        } else {
            if !self
                .grants
                .iter()
                .any(|grant| grant.admits(callee, directory))
            {
                return Err(ContainmentError::NotAdmitted);
            }
            let mut ancestors = self.ancestors.clone();
            ancestors.push(self.id.clone());
            Card {
                id,
                ancestors,
                ..self.clone()
            }
        };
        for bound in self
            .confinement
            .iter()
            .chain(std::iter::once(&invocation))
            .map(|invocation| Bound::Invocation(invocation.clone()))
        {
            if !child.bounds.contains(&bound) {
                child.bounds.push(bound);
            }
        }
        child.confinement = Some(invocation);
        Card {
            confinement: child.confinement.clone(),
            ..self.clone()
        }
        .contains(&child, directory)?;
        Ok(child)
    }

    fn check_not_ended(&self, now: Timestamp) -> Result<(), ContainmentError> {
        if self.revoked_at.is_some()
            || self
                .bounds
                .iter()
                .any(|bound| matches!(bound, Bound::Time(end) if *end <= now))
        {
            return Err(ContainmentError::SourceEnded);
        }
        Ok(())
    }

    /// Whether `child` narrows this card: each child grant is split into one grant per verb that
    /// it covers, each piece that no child `except` grant removes is inside one grant of this
    /// card, the child's own `except` grants keep each exception of this card that may overlap
    /// such a piece, the child keeps every condition, bound, ancestor and the confinement, and it
    /// carries the token permission only where this card does. A child `except` grant removes a
    /// piece only when it removes every operation that the piece allows, and it keeps an
    /// exception of this card only when it removes every operation with the piece's verb that
    /// the exception removes. Exceptions are compared with the rules that remove an operation,
    /// not with the rules of [`Grant::contains`] that allow one. A piece for one principal needs
    /// no copy of an exception that provably never admits that principal (see `never_admits`).
    /// Resources and owners are compared as written, so a child that is narrower only through an
    /// exception on part of a resource or an owner is refused.
    pub fn contains(
        &self,
        child: &Card,
        directory: &dyn Directory,
    ) -> Result<(), ContainmentError> {
        for grant in &child.grants {
            for piece in verb_pieces(grant)? {
                if child
                    .except
                    .iter()
                    .any(|except| removes_piece(except, &piece, directory))
                {
                    continue;
                }
                if !self
                    .grants
                    .iter()
                    .any(|source| source.contains(&piece, directory))
                {
                    return Err(ContainmentError::GrantNotContained(Box::new(piece)));
                }
                for except in &self.except {
                    if may_overlap(except, &piece, directory)
                        && !never_admits(except, &piece, directory.golem_issuer())
                        && !except_kept(except, &piece, &child.except, directory)
                    {
                        return Err(ContainmentError::ExceptNotKept {
                            grant: Box::new(piece),
                            except: Box::new(except.clone()),
                        });
                    }
                }
            }
        }
        if child.token_permission && !self.token_permission {
            return Err(ContainmentError::TokenPermissionNotHeld);
        }
        if !self
            .conditions
            .iter()
            .all(|condition| condition_kept(condition, &child.conditions))
        {
            return Err(ContainmentError::ConditionNotKept);
        }
        if !self
            .bounds
            .iter()
            .all(|bound| bound_kept(bound, &child.bounds))
        {
            return Err(ContainmentError::BoundNotKept);
        }
        if child.confinement != self.confinement {
            return Err(ContainmentError::ConfinementChanged);
        }
        let kept: HashSet<&CardId> = child.ancestors.iter().collect();
        if !self
            .ancestors
            .iter()
            .chain(std::iter::once(&self.id))
            .all(|ancestor| kept.contains(ancestor))
        {
            return Err(ContainmentError::AncestorNotKept);
        }
        Ok(())
    }
}

impl Grant {
    /// Whether every operation that `child` allows, for every principal that its recipient
    /// admits, this grant also allows. A placeholder contains the same placeholder in the same
    /// place, and also one principal's value where `child` admits only that principal and this
    /// grant admits it.
    pub fn contains(&self, child: &Grant, directory: &dyn Directory) -> bool {
        resource_contains(self.resource(), child.resource()) && self.reaches(child, directory)
    }

    /// [`Grant::contains`] without the resources: the class, the verb, the recipients and the
    /// owner.
    pub(super) fn reaches(&self, child: &Grant, directory: &dyn Directory) -> bool {
        self.class() == child.class()
            && verb_contains(self, child)
            && recipient_covers(self, child, directory)
            && owner_contains(self, child, directory)
    }

    /// Whether this grant, used as an exception, may remove an operation that `child` allows,
    /// whatever the resources. The verb `*` covers every verb of the class here, including the
    /// verbs that a grant must name. The exception removes only for a principal that its
    /// recipient may admit. Owner placeholders take the value of `child`'s single principal. An
    /// owner or a recipient that the patterns cannot settle may remove the operation.
    pub(super) fn may_remove(&self, child: &Grant, directory: &dyn Directory) -> bool {
        if self.class() != child.class() || (self.verb().is_some() && !verb_contains(self, child)) {
            return false;
        }
        let holder = single_holder(child, directory);
        let admits = match (child.recipient(), &holder) {
            // An authenticated principal that the patterns cannot place may be admitted.
            (Recipient::Set(_), None) => true,
            _ => recipient_may_admit(self, holder.as_ref(), directory),
        };
        if !admits {
            return false;
        }
        let owner = holder
            .as_ref()
            .and_then(|holder| resolve_owner(self.owner(), holder))
            .unwrap_or_else(|| self.owner().clone());
        !owners_disjoint(
            &scope(&owner, self.class(), &self.agent_fingerprints),
            &scope(child.owner(), child.class(), &child.agent_fingerprints),
            directory,
        )
    }

    /// Whether this grant's recipient admits the principal with `pair`. A recipient that still
    /// holds a placeholder admits no Golem principal.
    pub fn admits(&self, pair: &Pair, directory: &dyn Directory) -> bool {
        *self.recipient() == Recipient::Any
            || Holder::of_pair(pair, directory)
                .is_some_and(|holder| recipient_admits(self, &holder, directory))
    }

    /// This grant for the principal with `pair` alone: each placeholder takes the principal's
    /// value, and the recipient becomes the principal's exact form. The result is always
    /// inside this grant: a narrowing that would cover more, such as a wildcard verb that
    /// covers more verbs for the resolved owner, is refused.
    pub fn narrow_for(
        &self,
        pair: &Pair,
        directory: &dyn Directory,
    ) -> Result<Grant, ContainmentError> {
        let holder = Holder::of_pair(pair, directory).ok_or(ContainmentError::NotAdmitted)?;
        if !recipient_admits(self, &holder, directory) {
            return Err(ContainmentError::NotAdmitted);
        }
        let narrowed = narrow_for_holder(self, &holder)?;
        if !self.contains(&narrowed, directory) {
            return Err(ContainmentError::NarrowingWidens);
        }
        Ok(narrowed)
    }
}

/// Whether the directory places the principal with `pair`. A principal of another issuer is
/// always placed; a principal of this installation only when its subject parses and the
/// directory knows it.
pub(super) fn places(pair: &Pair, directory: &dyn Directory) -> bool {
    Holder::of_pair(pair, directory).is_some()
}

/// One principal, with the trusted facts that matching needs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Holder {
    /// A principal of another issuer: a person, or a Golem principal of another installation.
    External(Pair),
    Account(AccountPath),
    Agent {
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        place: AgentPlace,
    },
    Tool {
        place: EnvironmentPlace,
        tool_name: ToolName,
    },
}

impl Holder {
    fn of_pair(pair: &Pair, directory: &dyn Directory) -> Option<Self> {
        if pair.issuer != directory.golem_issuer() {
            return Some(Self::External(pair.clone()));
        }
        match pair.subject.parse::<GolemSubject>().ok()? {
            GolemSubject::Account { account_id } => {
                directory.account_path(&account_id).map(Self::Account)
            }
            GolemSubject::Agent {
                agent_id,
                fingerprint,
            } => {
                let agent_id = AgentId::from(agent_id);
                directory.agent(&agent_id).map(|place| Self::Agent {
                    agent_id,
                    fingerprint,
                    place,
                })
            }
            GolemSubject::Tool {
                environment_id,
                tool_name,
            } => directory
                .environment(&environment_id)
                .map(|place| Self::Tool { place, tool_name }),
        }
    }

    fn account(&self) -> Option<&AccountPath> {
        match self {
            Self::External(_) => None,
            Self::Account(path) => Some(path),
            Self::Agent { place, .. } => Some(&place.environment.account),
            Self::Tool { place, .. } => Some(&place.account),
        }
    }

    fn environment(&self) -> Option<&EnvironmentPlace> {
        match self {
            Self::Agent { place, .. } => Some(&place.environment),
            Self::Tool { place, .. } => Some(place),
            Self::External(_) | Self::Account(_) => None,
        }
    }

    fn scope(&self) -> Option<Scope> {
        match self {
            Self::External(_) => None,
            Self::Account(path) => Some(Scope::Account(Acct::Exact(path.clone()))),
            Self::Agent {
                agent_id,
                fingerprint,
                ..
            } => Some(Scope::Agent(*agent_id, Some(*fingerprint))),
            Self::Tool { place, tool_name } => {
                Some(Scope::Tool(place_env(place), tool_name.clone()))
            }
        }
    }
}

type Fingerprints = BTreeMap<AgentId, AgentFingerprint>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Acct {
    Holder,
    Exact(AccountPath),
    Subtree(AccountPath),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part<T> {
    Holder,
    Name(T),
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Env {
    account: Acct,
    application: Part<ApplicationName>,
    environment: Part<EnvironmentName>,
}

/// The principals that a selector matches, or the scope that an owner governs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Account(Acct),
    Env(Env),
    AgentType(Env, AgentTypeName),
    Agent(AgentId, Option<AgentFingerprint>),
    HolderAgent,
    Tool(Env, ToolName),
    ToolField(Vec<String>),
    ToolSelf,
    Entity(Class, EntityIdText),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    Owner,
    Recipient,
}

fn acct(pattern: &AccountPattern) -> Acct {
    match pattern {
        AccountPattern::Holder => Acct::Holder,
        AccountPattern::Exact(path) => Acct::Exact(path.clone()),
        AccountPattern::Subtree(path) => Acct::Subtree(path.clone()),
    }
}

fn env(pattern: &EnvironmentPattern) -> Env {
    match pattern {
        EnvironmentPattern::Holder => Env {
            account: Acct::Holder,
            application: Part::Holder,
            environment: Part::Holder,
        },
        EnvironmentPattern::HolderApplication => Env {
            account: Acct::Holder,
            application: Part::Holder,
            environment: Part::Any,
        },
        EnvironmentPattern::Path {
            account,
            application,
            environment,
        } => Env {
            account: acct(account),
            application: application.clone().map_or(Part::Any, Part::Name),
            environment: environment.clone().map_or(Part::Any, Part::Name),
        },
    }
}

fn place_env(place: &EnvironmentPlace) -> Env {
    Env {
        account: Acct::Exact(place.account.clone()),
        application: Part::Name(place.application.clone()),
        environment: Part::Name(place.environment.clone()),
    }
}

fn scope(owner: &OwnerPattern, class: Class, fingerprints: &Fingerprints) -> Scope {
    match owner {
        OwnerPattern::Account(account) => Scope::Account(acct(account)),
        OwnerPattern::Environment(environment) => Scope::Env(env(environment)),
        OwnerPattern::AgentType {
            environment,
            agent_type,
        } => Scope::AgentType(env(environment), agent_type.clone()),
        OwnerPattern::Agent(id) => Scope::Agent(*id, fingerprints.get(id).copied()),
        OwnerPattern::HolderAgent => Scope::HolderAgent,
        OwnerPattern::Tool {
            environment,
            tool_name,
        } => Scope::Tool(env(environment), tool_name.clone()),
        OwnerPattern::ToolField(path) => Scope::ToolField(path.clone()),
        OwnerPattern::ToolSelf => Scope::ToolSelf,
        OwnerPattern::Entity(id) => Scope::Entity(class, id.clone()),
    }
}

fn acct_contains(parent: &Acct, child: &Acct) -> bool {
    match (parent, child) {
        (Acct::Holder, Acct::Holder) => true,
        (Acct::Exact(a), Acct::Exact(b)) => a == b,
        (Acct::Subtree(a), Acct::Exact(b) | Acct::Subtree(b)) => a.contains(b),
        _ => false,
    }
}

fn part_contains<T: PartialEq>(parent: &Part<T>, child: &Part<T>) -> bool {
    match (parent, child) {
        (Part::Any, _) | (Part::Holder, Part::Holder) => true,
        (Part::Name(a), Part::Name(b)) => a == b,
        _ => false,
    }
}

fn env_contains(parent: &Env, child: &Env) -> bool {
    acct_contains(&parent.account, &child.account)
        && part_contains(&parent.application, &child.application)
        && part_contains(&parent.environment, &child.environment)
}

fn holder_env() -> Env {
    Env {
        account: Acct::Holder,
        application: Part::Holder,
        environment: Part::Holder,
    }
}

/// The scope of the entity's owner, from the directory.
fn entity_owner_scope(class: Class, id: &EntityIdText, directory: &dyn Directory) -> Option<Scope> {
    Some(match directory.entity_owner(class, id)? {
        EntityOwner::Account(path) => Scope::Account(Acct::Exact(path)),
        EntityOwner::Environment(place) => Scope::Env(place_env(&place)),
        EntityOwner::Agent {
            agent_id,
            fingerprint,
        } => Scope::Agent(agent_id, Some(fingerprint)),
        EntityOwner::Tool { place, tool_name } => Scope::Tool(place_env(&place), tool_name),
    })
}

/// Whether `parent` covers `child`. In owner position an account covers the environments,
/// agents, tools and entities in it; in recipient position an account selector matches account
/// principals only.
fn scope_contains(
    parent: &Scope,
    child: &Scope,
    position: Position,
    directory: &dyn Directory,
) -> bool {
    if let Scope::Entity(class, id) = child {
        if parent == child {
            return true;
        }
        return position == Position::Owner
            && entity_owner_scope(*class, id, directory)
                .is_some_and(|owner| scope_contains(parent, &owner, position, directory));
    }
    let agent_env = |id: &AgentId| {
        directory
            .agent(id)
            .map(|place| (place_env(&place.environment), place.agent_type))
    };
    match (parent, child) {
        (Scope::Account(a), Scope::Account(b)) => acct_contains(a, b),
        (Scope::Account(a), _) if position == Position::Owner => match child {
            Scope::Env(e) | Scope::AgentType(e, _) | Scope::Tool(e, _) => {
                acct_contains(a, &e.account)
            }
            Scope::Agent(id, _) => agent_env(id).is_some_and(|(e, _)| acct_contains(a, &e.account)),
            Scope::HolderAgent | Scope::ToolSelf => *a == Acct::Holder,
            _ => false,
        },
        (Scope::Env(p), Scope::Env(c) | Scope::AgentType(c, _) | Scope::Tool(c, _)) => {
            env_contains(p, c)
        }
        (Scope::Env(p), Scope::Agent(id, _)) => {
            agent_env(id).is_some_and(|(e, _)| env_contains(p, &e))
        }
        (Scope::Env(p), Scope::HolderAgent | Scope::ToolSelf) => env_contains(p, &holder_env()),
        (Scope::AgentType(p, pt), Scope::AgentType(c, ct)) => pt == ct && env_contains(p, c),
        (Scope::AgentType(p, pt), Scope::Agent(id, _)) => {
            agent_env(id).is_some_and(|(e, t)| t == *pt && env_contains(p, &e))
        }
        (Scope::Agent(pid, pf), Scope::Agent(cid, cf)) => pid == cid && pf.is_some() && pf == cf,
        (Scope::Tool(p, pn), Scope::Tool(c, cn)) => pn == cn && env_contains(p, c),
        (Scope::HolderAgent, Scope::HolderAgent) | (Scope::ToolSelf, Scope::ToolSelf) => true,
        (Scope::ToolField(a), Scope::ToolField(b)) => a == b,
        _ => false,
    }
}

fn verb_contains(parent: &Grant, child: &Grant) -> bool {
    match child.verb() {
        Some(verb) => parent.covers_verb(verb),
        None => child
            .class()
            .verbs()
            .into_iter()
            .filter(|verb| child.covers_verb(*verb))
            .all(|verb| parent.covers_verb(verb)),
    }
}

pub(super) fn resource_contains(parent: &ResourcePattern, child: &ResourcePattern) -> bool {
    use ResourcePattern as R;
    if wildcard_network_host(parent) && named_network_host(child) {
        // A wildcard host reaches public socket addresses only, and a named host also reaches
        // private ones, so no wildcard host contains a named host.
        return false;
    }
    if star_host_with_ports(parent) && host_other_than_star(child) {
        // A host of exactly `*` with ports allows no name lookup, and every other host allows
        // one, so such a host contains only a host of exactly `*`.
        return false;
    }
    match (parent, child) {
        (R::Any, _) | (R::Empty, R::Empty) => true,
        (
            R::Filesystem(FilesystemResourcePattern::Path(a)),
            R::Filesystem(FilesystemResourcePattern::Path(b)),
        ) => path_contains(&a.segments, &b.segments),
        (R::Network(a), R::Network(b)) => Subsumes::subsumes(a, b),
        (R::Secret(a), R::Secret(b)) => Subsumes::subsumes(a, b),
        (R::Tool(a), R::Tool(b)) => Subsumes::subsumes(a, b),
        (R::Oplog(a), R::Oplog(b)) => Subsumes::subsumes(a, b),
        (R::Kv(a), R::Kv(b)) => Subsumes::subsumes(a, b),
        (R::Blob(a), R::Blob(b)) => Subsumes::subsumes(a, b),
        (R::Rdbms(a), R::Rdbms(b)) => Subsumes::subsumes(a, b),
        (R::Pair(a), R::Pair(b)) => a == b,
        (R::Card(a), R::Card(b)) => a == b,
        (R::Text(a), R::Text(b)) => a == b,
        _ => false,
    }
}

/// Whether a network resource names its host with a wildcard. `*` is the wildcard resource of
/// every class, so it counts here too.
fn wildcard_network_host(resource: &ResourcePattern) -> bool {
    match resource {
        ResourcePattern::Any | ResourcePattern::Network(NetworkResourcePattern::Any) => true,
        ResourcePattern::Network(NetworkResourcePattern::HostPort { host, .. }) => {
            host.contains('*')
        }
        _ => false,
    }
}

fn named_network_host(resource: &ResourcePattern) -> bool {
    matches!(
        resource,
        ResourcePattern::Network(NetworkResourcePattern::HostPort { host, .. }) if !host.contains('*')
    )
}

fn star_host_with_ports(resource: &ResourcePattern) -> bool {
    matches!(
        resource,
        ResourcePattern::Network(NetworkResourcePattern::HostPort { host, ports })
            if host == "*" && *ports != PortPattern::Any
    )
}

fn host_other_than_star(resource: &ResourcePattern) -> bool {
    matches!(
        resource,
        ResourcePattern::Network(NetworkResourcePattern::HostPort { host, .. }) if host != "*"
    )
}

fn owner_contains(parent: &Grant, child: &Grant, directory: &dyn Directory) -> bool {
    let class = parent.class();
    scope_contains(
        &scope(parent.owner(), class, &parent.agent_fingerprints),
        &scope(child.owner(), class, &child.agent_fingerprints),
        Position::Owner,
        directory,
    ) || owner_contains_for_holder(parent, child, directory)
}

/// [`owner_contains`] for the one principal that `child`'s recipient admits, with each
/// placeholder of both owners resolved for that principal.
fn owner_contains_for_holder(parent: &Grant, child: &Grant, directory: &dyn Directory) -> bool {
    let class = parent.class();
    let Some(holder) = single_holder(child, directory) else {
        return false;
    };
    if !recipient_admits(parent, &holder, directory) {
        return false;
    }
    let (Some(parent_owner), Some(child_owner)) = (
        resolve_owner(parent.owner(), &holder),
        resolve_owner(child.owner(), &holder),
    ) else {
        return false;
    };
    // `?agent` takes the holder's fingerprint. An agent named by ID keeps only the fingerprint
    // that its grant records.
    let with_holder = |grant: &Grant| {
        let mut fingerprints = grant.agent_fingerprints.clone();
        if let (
            OwnerPattern::HolderAgent,
            Holder::Agent {
                agent_id,
                fingerprint,
                ..
            },
        ) = (grant.owner(), &holder)
        {
            fingerprints.insert(*agent_id, *fingerprint);
        }
        fingerprints
    };
    scope_contains(
        &scope(&parent_owner, class, &with_holder(parent)),
        &scope(&child_owner, class, &with_holder(child)),
        Position::Owner,
        directory,
    )
}

/// The one principal that a grant's recipient admits, when the recipient names exactly one.
fn single_holder(grant: &Grant, directory: &dyn Directory) -> Option<Holder> {
    match grant.recipient() {
        Recipient::Set(patterns) => match patterns.as_slice() {
            [only] => exact_holder(only, &grant.agent_fingerprints, directory),
            _ => None,
        },
        Recipient::Any => None,
    }
}

fn exact_holder(
    pattern: &PrincipalPattern,
    fingerprints: &Fingerprints,
    directory: &dyn Directory,
) -> Option<Holder> {
    match pattern {
        PrincipalPattern::Pair(PairPattern {
            issuer: PairPart::Text(issuer),
            subject: PairPart::Text(subject),
        }) => Holder::of_pair(&Pair::new(issuer, subject), directory),
        PrincipalPattern::Selector(OwnerPattern::Agent(agent_id)) => Some(Holder::Agent {
            agent_id: *agent_id,
            fingerprint: *fingerprints.get(agent_id)?,
            place: directory.agent(agent_id)?,
        }),
        PrincipalPattern::Selector(OwnerPattern::Account(AccountPattern::Exact(path))) => {
            Some(Holder::Account(path.clone()))
        }
        PrincipalPattern::Selector(OwnerPattern::Tool {
            environment:
                EnvironmentPattern::Path {
                    account: AccountPattern::Exact(account),
                    application: Some(application),
                    environment: Some(environment),
                },
            tool_name,
        }) => Some(Holder::Tool {
            place: EnvironmentPlace {
                account: account.clone(),
                application: application.clone(),
                environment: environment.clone(),
            },
            tool_name: tool_name.clone(),
        }),
        _ => None,
    }
}

fn pattern_admits(
    pattern: &PrincipalPattern,
    fingerprints: &Fingerprints,
    holder: &Holder,
    directory: &dyn Directory,
) -> bool {
    match pattern {
        PrincipalPattern::Pair(pair) => {
            let (issuer, subject) = match holder {
                Holder::External(pair) => (pair.issuer.as_str(), Some(pair.subject.as_str())),
                _ => (directory.golem_issuer(), None),
            };
            let issuer_matches = match &pair.issuer {
                PairPart::Star => true,
                PairPart::Text(text) => text == issuer,
            };
            issuer_matches
                && match &pair.subject {
                    PairPart::Star => true,
                    PairPart::Text(text) => match subject {
                        Some(subject) => text == subject,
                        None => {
                            Holder::of_pair(&Pair::new(issuer, text), directory).as_ref()
                                == Some(holder)
                        }
                    },
                }
        }
        PrincipalPattern::Selector(selector) => holder.scope().is_some_and(|child| {
            scope_contains(
                &scope(selector, Class::Agent, fingerprints),
                &child,
                Position::Recipient,
                directory,
            )
        }),
    }
}

fn pattern_covers(
    parent: &PrincipalPattern,
    parent_fingerprints: &Fingerprints,
    child: &PrincipalPattern,
    child_fingerprints: &Fingerprints,
    directory: &dyn Directory,
) -> bool {
    let part_covers = |p: &PairPart, c: &PairPart| p == &PairPart::Star || p == c;
    let structural = match (parent, child) {
        (PrincipalPattern::Pair(p), PrincipalPattern::Pair(c)) => {
            part_covers(&p.issuer, &c.issuer) && part_covers(&p.subject, &c.subject)
        }
        (PrincipalPattern::Pair(p), PrincipalPattern::Selector(_)) => {
            p.subject == PairPart::Star
                && part_covers(
                    &p.issuer,
                    &PairPart::Text(directory.golem_issuer().to_string()),
                )
        }
        (PrincipalPattern::Selector(p), PrincipalPattern::Selector(c)) => scope_contains(
            &scope(p, Class::Agent, parent_fingerprints),
            &scope(c, Class::Agent, child_fingerprints),
            Position::Recipient,
            directory,
        ),
        (PrincipalPattern::Selector(_), PrincipalPattern::Pair(_)) => false,
    };
    structural
        || exact_holder(child, child_fingerprints, directory)
            .is_some_and(|holder| pattern_admits(parent, parent_fingerprints, &holder, directory))
}

fn recipient_covers(parent: &Grant, child: &Grant, directory: &dyn Directory) -> bool {
    match (parent.recipient(), child.recipient()) {
        (Recipient::Any, _) => true,
        (Recipient::Set(_), Recipient::Any) => false,
        (Recipient::Set(parents), Recipient::Set(children)) => children.iter().all(|c| {
            parents.iter().any(|p| {
                pattern_covers(
                    p,
                    &parent.agent_fingerprints,
                    c,
                    &child.agent_fingerprints,
                    directory,
                )
            })
        }),
    }
}

/// Whether an exception's recipient may admit `holder`, or an anonymous caller when `holder` is
/// `None`. `*` admits every caller, and a recipient that names principals admits no anonymous
/// caller, as for grants. Each placeholder of a selector takes the principal's value first, and
/// a selector with a placeholder that has no value for the principal does not admit it: such a
/// selector names a kind of principal that the principal is not. An agent named by ID whose
/// lifetime the exception does not record may admit the principal's agent.
fn recipient_may_admit(except: &Grant, holder: Option<&Holder>, directory: &dyn Directory) -> bool {
    let Recipient::Set(patterns) = except.recipient() else {
        return true;
    };
    let Some(holder) = holder else {
        return false;
    };
    patterns.iter().any(|pattern| {
        let resolved;
        let pattern = match pattern {
            PrincipalPattern::Selector(selector) => match resolve_owner(selector, holder) {
                Some(selector) => {
                    resolved = PrincipalPattern::Selector(selector);
                    &resolved
                }
                None => return false,
            },
            pair => pair,
        };
        pattern_admits(pattern, &except.agent_fingerprints, holder, directory)
            || matches!(
                (pattern, holder),
                (
                    PrincipalPattern::Selector(OwnerPattern::Agent(id)),
                    Holder::Agent { agent_id, .. },
                ) if id == agent_id && !except.agent_fingerprints.contains_key(id)
            )
    })
}

fn recipient_admits(grant: &Grant, holder: &Holder, directory: &dyn Directory) -> bool {
    match grant.recipient() {
        Recipient::Any => true,
        Recipient::Set(patterns) => patterns
            .iter()
            .any(|pattern| pattern_admits(pattern, &grant.agent_fingerprints, holder, directory)),
    }
}

pub(super) fn exact_environment(place: &EnvironmentPlace) -> EnvironmentPattern {
    EnvironmentPattern::Path {
        account: AccountPattern::Exact(place.account.clone()),
        application: Some(place.application.clone()),
        environment: Some(place.environment.clone()),
    }
}

fn resolve_environment(
    pattern: &EnvironmentPattern,
    holder: &Holder,
) -> Option<EnvironmentPattern> {
    Some(match pattern {
        EnvironmentPattern::Holder => exact_environment(holder.environment()?),
        EnvironmentPattern::HolderApplication => {
            let place = holder.environment()?;
            EnvironmentPattern::Path {
                account: AccountPattern::Exact(place.account.clone()),
                application: Some(place.application.clone()),
                environment: None,
            }
        }
        EnvironmentPattern::Path {
            account: AccountPattern::Holder,
            application,
            environment,
        } => EnvironmentPattern::Path {
            account: AccountPattern::Exact(holder.account()?.clone()),
            application: application.clone(),
            environment: environment.clone(),
        },
        other => other.clone(),
    })
}

/// The owner with each placeholder replaced by the holder's value, or `None` when a
/// placeholder has no value for the holder.
fn resolve_owner(owner: &OwnerPattern, holder: &Holder) -> Option<OwnerPattern> {
    Some(match owner {
        OwnerPattern::Account(AccountPattern::Holder) => {
            OwnerPattern::Account(AccountPattern::Exact(holder.account()?.clone()))
        }
        OwnerPattern::Environment(environment) => {
            OwnerPattern::Environment(resolve_environment(environment, holder)?)
        }
        OwnerPattern::AgentType {
            environment,
            agent_type,
        } => OwnerPattern::AgentType {
            environment: resolve_environment(environment, holder)?,
            agent_type: agent_type.clone(),
        },
        OwnerPattern::Tool {
            environment,
            tool_name,
        } => OwnerPattern::Tool {
            environment: resolve_environment(environment, holder)?,
            tool_name: tool_name.clone(),
        },
        OwnerPattern::HolderAgent => match holder {
            Holder::Agent { agent_id, .. } => OwnerPattern::Agent(*agent_id),
            _ => return None,
        },
        OwnerPattern::ToolSelf => match holder {
            Holder::Tool { place, tool_name } => OwnerPattern::Tool {
                environment: exact_environment(place),
                tool_name: tool_name.clone(),
            },
            _ => return None,
        },
        other => other.clone(),
    })
}

fn narrow_for_holder(grant: &Grant, holder: &Holder) -> Result<Grant, ContainmentError> {
    let recipient = match holder {
        Holder::External(pair) => {
            if pair.issuer.contains('*') || pair.subject.contains('*') {
                return Err(ContainmentError::NoExactRecipient);
            }
            PrincipalPattern::Pair(PairPattern {
                issuer: PairPart::Text(pair.issuer.clone()),
                subject: PairPart::Text(pair.subject.clone()),
            })
        }
        Holder::Account(path) => {
            PrincipalPattern::Selector(OwnerPattern::Account(AccountPattern::Exact(path.clone())))
        }
        Holder::Agent { agent_id, .. } => {
            PrincipalPattern::Selector(OwnerPattern::Agent(*agent_id))
        }
        Holder::Tool { place, tool_name } => PrincipalPattern::Selector(OwnerPattern::Tool {
            environment: exact_environment(place),
            tool_name: tool_name.clone(),
        }),
    };
    resolve_for_holder(grant, holder, Recipient::Set(vec![recipient]))
}

/// The recipient with each placeholder of its selectors replaced by the holder's value, or
/// `None` when a placeholder has no value for the holder.
fn resolve_recipient(recipient: &Recipient, holder: &Holder) -> Option<Recipient> {
    Some(match recipient {
        Recipient::Any => Recipient::Any,
        Recipient::Set(patterns) => Recipient::Set(
            patterns
                .iter()
                .map(|pattern| match pattern {
                    PrincipalPattern::Selector(selector) => {
                        resolve_owner(selector, holder).map(PrincipalPattern::Selector)
                    }
                    pair => Some(pair.clone()),
                })
                .collect::<Option<_>>()?,
        ),
    })
}

/// The grant with each placeholder of its owner replaced by the holder's value, and with
/// `recipient` as its recipient.
fn resolve_for_holder(
    grant: &Grant,
    holder: &Holder,
    recipient: Recipient,
) -> Result<Grant, ContainmentError> {
    let owner =
        resolve_owner(grant.owner(), holder).ok_or(ContainmentError::PlaceholderHasNoValue)?;
    let mut narrowed = Grant::new(
        grant.class(),
        owner,
        recipient,
        grant.verb(),
        grant.resource().clone(),
    )?;
    narrowed.agent_fingerprints = grant.agent_fingerprints.clone();
    // One map holds the fingerprints of the owner and the recipient, so a grant that records
    // another lifetime of the holder's agent cannot name the holder as well.
    if let Holder::Agent {
        agent_id,
        fingerprint,
        ..
    } = holder
        && *narrowed
            .agent_fingerprints
            .entry(*agent_id)
            .or_insert(*fingerprint)
            != *fingerprint
    {
        return Err(ContainmentError::AgentLifetimeConflict);
    }
    Ok(narrowed)
}

/// The grant split into one grant per verb that it covers. A grant with a named verb is one
/// piece. A wildcard grant has one piece for each verb that the wildcard covers for its owner.
fn verb_pieces(grant: &Grant) -> Result<Vec<Grant>, ContainmentError> {
    if grant.verb().is_some() {
        return Ok(vec![grant.clone()]);
    }
    grant
        .class()
        .verbs()
        .into_iter()
        .filter(|verb| grant.covers_verb(*verb))
        .map(|verb| {
            let mut piece = Grant::new(
                grant.class(),
                grant.owner().clone(),
                grant.recipient().clone(),
                Some(verb),
                grant.resource().clone(),
            )?;
            piece.agent_fingerprints = grant.agent_fingerprints.clone();
            Ok(piece)
        })
        .collect()
}

/// Whether the exception `except` may remove an operation that `piece` allows. The wildcard
/// verb of an exception covers every verb of its class, also the verbs that a grant must name.
/// Every answer that the patterns cannot settle is `true`, so a source exception is never
/// skipped by mistake.
fn may_overlap(except: &Grant, piece: &Grant, directory: &dyn Directory) -> bool {
    except.class() == piece.class()
        && except.verb().is_none_or(|verb| piece.covers_verb(verb))
        && !resources_disjoint(except.resource(), piece.resource())
        && !owners_disjoint(
            &scope(except.owner(), except.class(), &except.agent_fingerprints),
            &scope(piece.owner(), piece.class(), &piece.agent_fingerprints),
            directory,
        )
}

pub(super) fn resources_disjoint(a: &ResourcePattern, b: &ResourcePattern) -> bool {
    match (a, b) {
        (
            ResourcePattern::Filesystem(FilesystemResourcePattern::Path(a)),
            ResourcePattern::Filesystem(FilesystemResourcePattern::Path(b)),
        ) => !paths_overlap(&a.segments, &b.segments),
        (ResourcePattern::Pair(a), ResourcePattern::Pair(b)) => a != b,
        // Two card IDs are never disjoint: a grant on a card also reaches its descendants, and
        // the grant text does not say which cards descend from which.
        _ => false,
    }
}

/// Whether two path patterns match a common path. The table holds one answer for each pair
/// of positions, so the work is the product of the path lengths and needs no recursion.
fn paths_overlap(a: &[FilesystemPathSegmentPattern], b: &[FilesystemPathSegmentPattern]) -> bool {
    use FilesystemPathSegmentPattern as S;
    // `below[j]` answers for the positions (i + 1, j), and `row[j]` for (i, j).
    let mut below = vec![false; b.len() + 1];
    for i in (0..=a.len()).rev() {
        let mut row = vec![false; b.len() + 1];
        for j in (0..=b.len()).rev() {
            row[j] = match (a.get(i), b.get(j)) {
                (None, None) => true,
                (Some(S::GlobStar), _) => below[j] || (j < b.len() && row[j + 1]),
                (_, Some(S::GlobStar)) => row[j + 1] || (i < a.len() && below[j]),
                (None, _) | (_, None) => false,
                (Some(S::Literal(x)), Some(S::Literal(y))) if x != y => false,
                _ => below[j + 1],
            };
        }
        below = row;
    }
    below[0]
}

/// Whether the path pattern `parent` matches every path that `child` matches, with the same
/// answers as the 1.6 subsumption of filesystem paths. The table holds one answer for each
/// pair of positions, so the work is the product of the path lengths and needs no recursion.
fn path_contains(
    parent: &[FilesystemPathSegmentPattern],
    child: &[FilesystemPathSegmentPattern],
) -> bool {
    use FilesystemPathSegmentPattern as S;
    // `below[j]` answers for the positions (i + 1, j), and `row[j]` for (i, j).
    let mut below = vec![false; child.len() + 1];
    for i in (0..=parent.len()).rev() {
        let mut row = vec![false; child.len() + 1];
        for j in (0..=child.len()).rev() {
            row[j] = match parent.get(i) {
                None => j == child.len(),
                Some(S::GlobStar) => {
                    i + 1 == parent.len() || below[j] || (j < child.len() && row[j + 1])
                }
                Some(segment) => {
                    let covers = match (segment, child.get(j)) {
                        (S::Star, Some(S::Literal(_) | S::Star)) => true,
                        (S::Literal(x), Some(S::Literal(y))) => x == y,
                        _ => false,
                    };
                    covers && below[j + 1]
                }
            };
        }
        below = row;
    }
    below[0]
}

/// Whether no account matches both patterns. An account that the holder decides may match
/// anything.
fn accts_disjoint(a: &Acct, b: &Acct) -> bool {
    match (a, b) {
        (Acct::Exact(x), Acct::Exact(y)) => x != y,
        (Acct::Exact(x), Acct::Subtree(y)) | (Acct::Subtree(y), Acct::Exact(x)) => !y.contains(x),
        (Acct::Subtree(x), Acct::Subtree(y)) => !x.contains(y) && !y.contains(x),
        (Acct::Holder, _) | (_, Acct::Holder) => false,
    }
}

fn owners_disjoint(a: &Scope, b: &Scope, directory: &dyn Directory) -> bool {
    let envs_disjoint = |a: &Env, b: &Env| {
        accts_disjoint(&a.account, &b.account)
            || matches!((&a.application, &b.application), (Part::Name(x), Part::Name(y)) if x != y)
            || matches!((&a.environment, &b.environment), (Part::Name(x), Part::Name(y)) if x != y)
    };
    let agent_env = |id: &AgentId| {
        directory
            .agent(id)
            .map(|place| place_env(&place.environment))
    };
    match (a, b) {
        (Scope::Entity(_, x), Scope::Entity(_, y)) => x != y,
        (Scope::Entity(class, id), other) | (other, Scope::Entity(class, id)) => {
            entity_owner_scope(*class, id, directory)
                .is_some_and(|owner| owners_disjoint(&owner, other, directory))
        }
        (Scope::Account(x), Scope::Account(y)) => accts_disjoint(x, y),
        (Scope::Account(x), Scope::Env(e) | Scope::AgentType(e, _) | Scope::Tool(e, _))
        | (Scope::Env(e) | Scope::AgentType(e, _) | Scope::Tool(e, _), Scope::Account(x)) => {
            accts_disjoint(x, &e.account)
        }
        (Scope::Account(x), Scope::Agent(id, _)) | (Scope::Agent(id, _), Scope::Account(x)) => {
            agent_env(id).is_some_and(|agent| accts_disjoint(x, &agent.account))
        }
        (Scope::Tool(..), Scope::Agent(..) | Scope::AgentType(..))
        | (Scope::Agent(..) | Scope::AgentType(..), Scope::Tool(..)) => true,
        (Scope::Agent(x, _), Scope::Agent(y, _)) => x != y,
        (Scope::AgentType(e1, t1), Scope::AgentType(e2, t2)) => t1 != t2 || envs_disjoint(e1, e2),
        (Scope::Tool(e1, n1), Scope::Tool(e2, n2)) => n1 != n2 || envs_disjoint(e1, e2),
        (Scope::Env(e1), Scope::Env(e2) | Scope::AgentType(e2, _) | Scope::Tool(e2, _))
        | (Scope::AgentType(e1, _) | Scope::Tool(e1, _), Scope::Env(e2)) => envs_disjoint(e1, e2),
        (Scope::Agent(id, _), Scope::Env(e)) | (Scope::Env(e), Scope::Agent(id, _)) => {
            agent_env(id).is_some_and(|agent| envs_disjoint(&agent, e))
        }
        (Scope::Agent(id, _), Scope::AgentType(e, t))
        | (Scope::AgentType(e, t), Scope::Agent(id, _)) => {
            directory.agent(id).is_some_and(|place| {
                place.agent_type != *t || envs_disjoint(&place_env(&place.environment), e)
            })
        }
        _ => false,
    }
}

/// Whether the child's own exceptions remove every operation with `child_grant`'s verb that
/// the source exception removes. A child grant that serves one principal only needs the
/// exception for that principal: with the placeholders of its owner and recipient resolved for
/// the principal, or, when the recipient admits the principal, with the recipient narrowed to
/// the principal. The child grant admits only that principal, and a recipient placeholder takes
/// the requesting principal's value, so each form gives the principal the same answer.
fn except_kept(
    except: &Grant,
    child_grant: &Grant,
    child_except: &[Grant],
    directory: &dyn Directory,
) -> bool {
    // An identical exception removes exactly what `form` removes. `removes_all` alone refuses
    // it when `form` names an agent without a recorded fingerprint.
    let Some(verb) = child_grant.verb() else {
        return false;
    };
    let kept_in_child = |form: &Grant| {
        child_except
            .iter()
            .any(|kept| kept == form || removes_all(kept, form, verb, directory))
    };
    if kept_in_child(except) {
        return true;
    }
    single_holder(child_grant, directory).is_some_and(|holder| {
        let form_kept =
            |form: Result<Grant, ContainmentError>| form.is_ok_and(|form| kept_in_child(&form));
        form_kept(
            resolve_recipient(except.recipient(), &holder)
                .ok_or(ContainmentError::PlaceholderHasNoValue)
                .and_then(|recipient| resolve_for_holder(except, &holder, recipient)),
        ) || (recipient_admits(except, &holder, directory)
            && form_kept(narrow_for_holder(except, &holder)))
    })
}

/// The one principal of a piece, in a form that never changes.
enum FixedPrincipal<'a> {
    Agent(AgentId),
    External { issuer: &'a str, subject: &'a str },
}

/// Whether the exception `except` never admits the one principal of `piece`, now and later.
/// The answer reads no [`Directory`]: a lookup can be incomplete, and a name can mean another
/// principal after a rename. So it compares only values that never change. It is `true` only
/// when the piece admits one agent by its ID, or one principal of another issuer, and each
/// pattern of the exception's recipient is an agent ID or a pair of another issuer that differs
/// from that principal. An agent ID with another lifetime is not apart, because a keyed agent
/// can be created again with the same ID. A pair of `golem_issuer` is never apart. The answer
/// also relies on `golem_issuer` staying the same: a pair that names a later issuer of this
/// installation as another issuer would give a wrong answer.
fn never_admits(except: &Grant, piece: &Grant, golem_issuer: &str) -> bool {
    let Some(principal) = fixed_principal(piece, golem_issuer) else {
        return false;
    };
    match except.recipient() {
        Recipient::Any => false,
        Recipient::Set(patterns) => patterns
            .iter()
            .all(|pattern| apart(pattern, &principal, golem_issuer)),
    }
}

/// The principal of `piece` when its recipient admits exactly one, named by a value that never
/// changes: an agent ID, a pair of `golem_issuer` for an agent, or a pair of another issuer.
fn fixed_principal<'a>(piece: &'a Grant, golem_issuer: &str) -> Option<FixedPrincipal<'a>> {
    let Recipient::Set(patterns) = piece.recipient() else {
        return None;
    };
    let [only] = patterns.as_slice() else {
        return None;
    };
    match only {
        PrincipalPattern::Selector(OwnerPattern::Agent(agent_id)) => {
            Some(FixedPrincipal::Agent(*agent_id))
        }
        PrincipalPattern::Pair(PairPattern {
            issuer: PairPart::Text(issuer),
            subject: PairPart::Text(subject),
        }) if issuer == golem_issuer => match subject.parse::<GolemSubject>().ok()? {
            GolemSubject::Agent { agent_id, .. } => {
                Some(FixedPrincipal::Agent(AgentId::from(agent_id)))
            }
            GolemSubject::Account { .. } | GolemSubject::Tool { .. } => None,
        },
        PrincipalPattern::Pair(PairPattern {
            issuer: PairPart::Text(issuer),
            subject: PairPart::Text(subject),
        }) => Some(FixedPrincipal::External { issuer, subject }),
        _ => None,
    }
}

/// Whether the recipient pattern never admits `principal`.
fn apart(pattern: &PrincipalPattern, principal: &FixedPrincipal, golem_issuer: &str) -> bool {
    match (pattern, principal) {
        (
            PrincipalPattern::Selector(OwnerPattern::Agent(other)),
            FixedPrincipal::Agent(agent_id),
        ) => other != agent_id,
        // An agent ID names a principal of the Golem issuer.
        (PrincipalPattern::Selector(OwnerPattern::Agent(_)), FixedPrincipal::External { .. }) => {
            true
        }
        (
            PrincipalPattern::Pair(PairPattern {
                issuer: PairPart::Text(other_issuer),
                subject: other_subject,
            }),
            _,
        ) if other_issuer != golem_issuer => match principal {
            FixedPrincipal::Agent(_) => true,
            FixedPrincipal::External { issuer, subject } => {
                other_issuer != issuer
                    || matches!(other_subject, PairPart::Text(other) if other != subject)
            }
        },
        _ => false,
    }
}

/// Whether the exception `kept` removes every operation with `verb` that the exception
/// `except` removes, for every caller. The rules that remove an operation differ from the rules
/// of [`Grant::contains`] that allow one: the wildcard verb covers every verb of the class, an
/// owner placeholder with no value for the caller removes every owner of the class, and a
/// network host with a wildcard also matches an address that is not public. Every answer that
/// the patterns cannot settle is `false`.
pub(super) fn removes_all(
    kept: &Grant,
    except: &Grant,
    verb: Verb,
    directory: &dyn Directory,
) -> bool {
    kept.class() == except.class()
        && kept.verb().is_none_or(|named| named == verb)
        && recipient_covers(kept, except, directory)
        && exception_owner_contains(kept, except, directory)
        && lifetimes_kept(kept, except)
        && exception_resource_contains(kept, except)
}

/// Whether the child exception `except` removes every operation that `piece` allows. The
/// evaluator refuses a part that names an address lookup, so a network piece allows no lookup,
/// and an exception with the same host and ports removes it.
pub(super) fn removes_piece(except: &Grant, piece: &Grant, directory: &dyn Directory) -> bool {
    piece
        .verb()
        .is_some_and(|verb| removes_all(except, piece, verb, directory))
}

/// The principals for which an owner placeholder has a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Valued {
    /// `?account`, and an environment pattern under `?account`: an account, or a principal of
    /// an account.
    Account,
    /// `?env` and `?app`: an agent or a tool.
    Environment,
    /// `?agent`.
    Agent,
    /// `{ self }`: a tool.
    Tool,
}

/// The principals for which the owner's placeholder has a value, or `None` for an owner without
/// a placeholder.
fn placeholder_values(owner: &OwnerPattern) -> Option<Valued> {
    let environment = |pattern: &EnvironmentPattern| match pattern {
        EnvironmentPattern::Holder | EnvironmentPattern::HolderApplication => {
            Some(Valued::Environment)
        }
        EnvironmentPattern::Path {
            account: AccountPattern::Holder,
            ..
        } => Some(Valued::Account),
        EnvironmentPattern::Path { .. } => None,
    };
    match owner {
        OwnerPattern::Account(AccountPattern::Holder) => Some(Valued::Account),
        OwnerPattern::Environment(pattern)
        | OwnerPattern::AgentType {
            environment: pattern,
            ..
        }
        | OwnerPattern::Tool {
            environment: pattern,
            ..
        } => environment(pattern),
        OwnerPattern::HolderAgent => Some(Valued::Agent),
        OwnerPattern::ToolSelf => Some(Valued::Tool),
        OwnerPattern::Account(_)
        | OwnerPattern::Agent(_)
        | OwnerPattern::ToolField(_)
        | OwnerPattern::Entity(_) => None,
    }
}

/// Whether the exception `kept` removes every owner that the exception `except` removes, for
/// every caller. An owner placeholder takes the caller's value, and a placeholder with no value
/// for the caller removes every owner of the class. So the owners are compared as written only
/// when `except`'s owner has no placeholder, or when both placeholders have a value for the
/// same principals: as written, `?env` covers `?agent`, but for a tool `?agent` removes every
/// agent and `?env` only the agents of the tool's environment. Otherwise they are compared for
/// the one principal that `except`'s recipient admits.
fn exception_owner_contains(kept: &Grant, except: &Grant, directory: &dyn Directory) -> bool {
    let class = kept.class();
    let as_written = match placeholder_values(except.owner()) {
        None => true,
        values => placeholder_values(kept.owner()) == values,
    };
    (as_written
        && scope_contains(
            &scope(kept.owner(), class, &kept.agent_fingerprints),
            &scope(except.owner(), class, &except.agent_fingerprints),
            Position::Owner,
            directory,
        ))
        || owner_contains_for_holder(kept, except, directory)
}

/// Whether `kept` records each lifetime that it records with the same lifetime in `except`,
/// when its recipient is `?agent`. One map holds the lifetimes of the owner and of the
/// recipient, so `?agent` admits the caller's agent only at the lifetime that the map records
/// for it. A recorded lifetime that `except` does not record would let a later lifetime of that
/// agent through.
fn lifetimes_kept(kept: &Grant, except: &Grant) -> bool {
    let holder_agent = PrincipalPattern::Selector(OwnerPattern::HolderAgent);
    !matches!(kept.recipient(), Recipient::Set(patterns) if patterns.contains(&holder_agent))
        || kept
            .agent_fingerprints
            .iter()
            .all(|(agent_id, fingerprint)| {
                except.agent_fingerprints.get(agent_id) == Some(fingerprint)
            })
}

/// Whether the resource of the exception `kept` matches every resource that the resource of
/// the exception `except` matches. A network host with a wildcard in an exception matches every
/// address, also one that is not public, so the network class compares the hosts as written,
/// without the rules of [`resource_contains`] for the addresses that a grant reaches. A network
/// exception blocks every port from its lowest to its highest port, so the ports are compared by
/// these bounds: `0-65535` blocks what a pattern without ports blocks, and `443-443` blocks what
/// `443` blocks.
fn exception_resource_contains(kept: &Grant, except: &Grant) -> bool {
    use ResourcePattern as R;
    if kept.class() != Class::Network {
        return resource_contains(kept.resource(), except.resource());
    }
    match (kept.resource(), except.resource()) {
        (R::Any | R::Network(NetworkResourcePattern::Any), _) | (R::Empty, R::Empty) => true,
        (kept, except) => match (host_and_ports(kept), host_and_ports(except)) {
            (Some((kept_host, kept_ports)), Some((host, ports))) => {
                host_pattern_subsumes(kept_host, host)
                    && kept_ports.start() <= ports.start()
                    && ports.end() <= kept_ports.end()
            }
            _ => false,
        },
    }
}

/// The host of a network exception and the inclusive bounds of the ports that it blocks. A
/// pattern without ports, and `*`, block every port from 0 to 65535. Only a request holds a
/// socket address or a lookup, so neither has bounds here.
fn host_and_ports(resource: &ResourcePattern) -> Option<(&str, RangeInclusive<u16>)> {
    let every_port = 0..=u16::MAX;
    match resource {
        ResourcePattern::Any | ResourcePattern::Network(NetworkResourcePattern::Any) => {
            Some(("*", every_port))
        }
        ResourcePattern::Network(NetworkResourcePattern::HostPort { host, ports }) => {
            let ports = match ports {
                PortPattern::Any => every_port,
                PortPattern::Single(port) => *port..=*port,
                PortPattern::Range { start, end } => *start..=*end,
            };
            Some((host.as_str(), ports))
        }
        _ => None,
    }
}

fn condition_kept(condition: &Condition, kept: &[Condition]) -> bool {
    match condition {
        Condition::SourceNetworks(source) => kept.iter().any(|kept| match kept {
            // An empty list is refused, so no reading of it can lift the source's limit.
            Condition::SourceNetworks(child) => {
                !child.is_empty()
                    && child
                        .iter()
                        .all(|network| source.iter().any(|outer| outer.0.contains(&network.0)))
            }
        }),
    }
}

/// `end` with whole milliseconds since 1970, as the binary codec of a card keeps it. The count
/// of milliseconds drops its fraction toward 1970, so the result lies between 1970 and `end`.
fn whole_milliseconds(end: Timestamp) -> Timestamp {
    let millis = end
        .0
        .duration_since(iso8601_timestamp::Timestamp::UNIX_EPOCH)
        .whole_milliseconds();
    i64::try_from(millis)
        .ok()
        .and_then(|millis| {
            iso8601_timestamp::Timestamp::UNIX_EPOCH
                .checked_add(iso8601_timestamp::Duration::milliseconds(millis))
        })
        .map_or(end, Timestamp)
}

/// A time bound is kept by any bound that ends no later. Every other bound is kept only by
/// itself.
fn bound_kept(bound: &Bound, kept: &[Bound]) -> bool {
    match bound {
        Bound::Time(end) => kept
            .iter()
            .any(|kept| matches!(kept, Bound::Time(child) if child <= end)),
        other => kept.contains(other),
    }
}

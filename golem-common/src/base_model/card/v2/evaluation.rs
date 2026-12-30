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

//! Evaluation: whether loaded cards and limits allow an operation for one principal. The
//! evaluator does no I/O and reads no clock. Every fact that the cards do not hold comes from a
//! [`Directory`] or from [`Observations`], and every error denies.

use super::containment::{exact_environment, places, resource_contains, resources_disjoint};
use super::grant::domain_text_fits;
use super::{
    AccountPattern, AgentPlace, Bound, Card, CardId, Condition, Directory, EntityOwner,
    EnvironmentPlace, Grant, InvocationRef, InvocationWallet, Limit, OwnerPattern, PairPart,
    PairPattern, ParseError, PrincipalPattern, Recipient, ResourcePattern, SourceNetwork, Token,
};
use crate::base_model::account::AccountId;
use crate::base_model::account_path::AccountPath;
use crate::base_model::authority::{
    ApplicationVerb, CardVerb, Class, EntityIdText, NetworkVerb, SessionRef, Verb,
};
use crate::base_model::caller::Pair;
use crate::base_model::card::ResourcePattern as _;
use crate::base_model::card::{
    BlobResourcePattern, FilesystemPathSegmentPattern, FilesystemResourcePattern,
    KvResourcePattern, NetworkResourcePattern, OplogResourcePattern, RdbmsResourcePattern,
    SecretKeySegmentPattern, SecretResourcePattern, ToolPatternError, ToolResourcePattern,
    canonical_ip_host,
};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::tool::ToolName;
use crate::base_model::{AgentFingerprint, AgentId, Timestamp};
use std::net::IpAddr;

/// Loaded facts about lifetimes and tombstones that a card does not hold.
pub trait Observations {
    /// Whether the card has a tombstone.
    fn revoked(&self, card: &CardId) -> Result<bool, ObservationError>;
    /// The fingerprint of the agent's current lifetime, or `None` when no agent has the ID.
    fn agent_fingerprint(
        &self,
        agent_id: &AgentId,
    ) -> Result<Option<AgentFingerprint>, ObservationError>;
    /// Whether the invocation's final outcome, its result, failure or cancellation, is
    /// recorded. A suspension, a crash and a cancellation request record no final outcome.
    fn invocation_ended(&self, invocation: &InvocationRef) -> Result<bool, ObservationError>;
    fn session_valid(&self, session: &SessionRef) -> Result<bool, ObservationError>;
    /// The full ancestor list of the card.
    fn ancestors(&self, card: &CardId) -> Result<Vec<CardId>, ObservationError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("observation failed: {0}")]
pub struct ObservationError(pub String);

/// How a candidate card reached the evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance<'a> {
    /// The principal's own wallet.
    Wallet,
    /// The principal's initial card.
    Initial,
    /// A creation card that the principal holds for the target.
    Creation,
    /// The card of a token that the principal presented.
    Token(&'a Token),
    /// The courtesy card of the route or package.
    Courtesy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate<'a> {
    pub card: &'a Card,
    pub provenance: Provenance<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A request that enters the installation, with its trusted source address, if any.
    Request { source: Option<IpAddr> },
    /// An operation of running code. Tokens and courtesy cards give no authority, and a card
    /// with a condition gives none either.
    Execution,
}

/// The entity that an operation part acts on, from verified metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartTarget {
    Account(AccountPath),
    Environment(EnvironmentPlace),
    /// An agent, with the fingerprint of its current lifetime, or `None` when the operation
    /// makes a new lifetime. The place holds the agent's environment and type from its
    /// metadata, or from the request for an agent that does not exist yet. Matching reads this
    /// agent's place from here, not from the [`Directory`].
    Agent {
        agent_id: AgentId,
        fingerprint: Option<AgentFingerprint>,
        place: AgentPlace,
    },
    Tool {
        environment: EnvironmentPlace,
        tool_name: ToolName,
    },
    Entity(EntityIdText),
    AgentType(AgentPlace),
}

/// One (class, verb, target) of an operation. The resource is a request: a socket address or a
/// tool invocation is matched as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub verb: Verb,
    pub target: PartTarget,
    pub resource: ResourcePattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Check<'a> {
    /// The authenticated principal, or `None` for an anonymous presenter.
    pub principal: Option<&'a Pair>,
    pub candidates: &'a [Candidate<'a>],
    /// The invocation wallet of the invocation that the operation is attributed to, or `None`
    /// when no invocation is attributed. Its cards cover only the parts that no candidate
    /// covers.
    pub invocation: Option<&'a InvocationWallet>,
    /// Every limit that applies to the principal. An anonymous presenter has none.
    pub limits: &'a [Limit],
    pub parts: &'a [Part],
    pub mode: Mode,
    pub now: Timestamp,
}

/// A card that covered a part, with the token that presented it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Support<'a> {
    /// The card, with its full ancestor list.
    pub card: &'a Card,
    pub token: Option<&'a Token>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evaluation<'a> {
    /// Every part is allowed; the supports are the union over the parts.
    Allow(Vec<Support<'a>>),
    Deny(Refusal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The first part, by index into [`Check::parts`], that no card covers or that a limit
    /// removes. Parts whose target is an agent or an entity are checked before every other
    /// part, each group in part order.
    NotCovered {
        part: usize,
    },
    Error(EvaluationError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvaluationError {
    #[error(transparent)]
    Observation(#[from] ObservationError),
    #[error(transparent)]
    ToolPattern(#[from] ToolPatternError),
    #[error("invalid operation part: {0}")]
    Part(#[from] ParseError),
    #[error("the token does not present the card it came with")]
    TokenCard,
    #[error("the directory cannot place the authenticated principal")]
    UnplacedPrincipal,
    /// A `connect` or `prove-identity` part that does not name a resolved IP address in its
    /// canonical form, a filesystem path with a `.` or `..` segment, or a domain that is not in
    /// lower case without a trailing dot.
    #[error("the part's resource is not in its checked form")]
    PartResource,
}

/// Evaluates the check. The request authority is the union of the usable candidates and the
/// usable cards of the invocation wallet, each after its own `except`, intersected with every
/// limit. Each part is supported by the first group of cards that covers it: the principal's
/// own cards (its wallet, its initial card and its creation cards), then the presented tokens
/// and the courtesy cards, then the invocation wallet. Every card of that group that covers the
/// part supports it, so a card of a later group never restricts what an issued card inherits
/// for a part that an earlier group covers. The own cards and the presented cards are matched
/// for every part, so that an error in either group denies. The invocation wallet is observed
/// only when a part needs it. An error in any step denies.
pub fn evaluate<'a>(
    check: &Check<'a>,
    directory: &dyn Directory,
    observations: &dyn Observations,
) -> Evaluation<'a> {
    match try_evaluate(check, directory, observations) {
        Ok(evaluation) => evaluation,
        Err(error) => Evaluation::Deny(Refusal::Error(error)),
    }
}

fn try_evaluate<'a>(
    check: &Check<'a>,
    directory: &dyn Directory,
    observations: &dyn Observations,
) -> Result<Evaluation<'a>, EvaluationError> {
    let targets = Targets {
        directory,
        parts: check.parts,
    };
    let directory: &dyn Directory = &targets;
    if check.principal.is_some_and(|pair| !places(pair, directory)) {
        return Err(EvaluationError::UnplacedPrincipal);
    }
    if !check.parts.iter().all(in_checked_form) {
        return Err(EvaluationError::PartResource);
    }
    let mut own = Vec::new();
    let mut presented = Vec::new();
    for candidate in check.candidates {
        if is_usable(candidate, None, check, observations)? {
            match candidate.provenance {
                Provenance::Wallet | Provenance::Initial | Provenance::Creation => {
                    own.push(*candidate)
                }
                Provenance::Token(_) | Provenance::Courtesy => presented.push(*candidate),
            }
        }
    }
    let mut lent: Option<Vec<Candidate<'a>>> = None;
    let recipient = match check.principal {
        Some(pair) => Recipient::Set(vec![PrincipalPattern::Pair(PairPattern {
            issuer: PairPart::Text(pair.issuer.clone()),
            subject: PairPart::Text(pair.subject.clone()),
        })]),
        None => Recipient::Any,
    };
    let mut order: Vec<usize> = (0..check.parts.len()).collect();
    order.sort_by_key(|index| {
        !matches!(
            check.parts[*index].target,
            PartTarget::Agent { .. } | PartTarget::Entity(_)
        )
    });
    let mut supports: Vec<Support<'a>> = Vec::new();
    for index in order {
        let part = &check.parts[index];
        let request = request_grant(part, recipient.clone())?;
        let withheld = check.principal.is_none() && withheld_from_anonymous(part.verb);
        let cover = |candidates: &[Candidate<'a>]| -> Result<Vec<Support<'a>>, EvaluationError> {
            let mut covering = Vec::new();
            for candidate in candidates {
                if withheld && candidate.provenance == Provenance::Courtesy {
                    continue;
                }
                if allowed_by(
                    &candidate.card.grants,
                    &candidate.card.except,
                    &request,
                    part,
                    directory,
                    observations,
                )? {
                    covering.push(Support {
                        card: candidate.card,
                        token: match candidate.provenance {
                            Provenance::Token(token) => Some(token),
                            _ => None,
                        },
                    });
                }
            }
            Ok(covering)
        };
        let by_own = cover(&own)?;
        let by_presented = cover(&presented)?;
        let covering = if !by_own.is_empty() {
            by_own
        } else if !by_presented.is_empty() {
            by_presented
        } else {
            if lent.is_none() {
                lent = Some(usable_lent(check, observations)?);
            }
            cover(lent.as_deref().unwrap_or_default())?
        };
        let covered = !covering.is_empty();
        for support in covering {
            if !supports.contains(&support) {
                supports.push(support);
            }
        }
        let mut capped = true;
        for limit in check.limits {
            capped &= allowed_by(
                limit.grants(),
                limit.except(),
                &request,
                part,
                directory,
                observations,
            )?;
        }
        if !covered || !capped {
            return Ok(Evaluation::Deny(Refusal::NotCovered { part: index }));
        }
    }
    Ok(Evaluation::Allow(supports))
}

/// The usable cards of the invocation wallet. A card confined to the wallet's own invocation is
/// usable here.
fn usable_lent<'a>(
    check: &Check<'a>,
    observations: &dyn Observations,
) -> Result<Vec<Candidate<'a>>, EvaluationError> {
    let mut lent = Vec::new();
    if let Some(wallet) = check.invocation {
        for card in wallet.cards() {
            let candidate = Candidate {
                card,
                provenance: Provenance::Wallet,
            };
            if is_usable(&candidate, Some(wallet.invocation()), check, observations)? {
                lent.push(candidate);
            }
        }
    }
    Ok(lent)
}

/// Whether the part's resource is in the form that matching assumes: the resource kind of the
/// part's class, a `connect` or a `prove-identity` that names the IP address it resolved, in its
/// canonical text form, with linked hostnames in lower case and without a trailing dot (D20,
/// D28), a filesystem path without a `.` or `..` segment, and a domain in its one form.
fn in_checked_form(part: &Part) -> bool {
    let class = part.verb.class();
    if matches!(
        part.verb,
        Verb::Network(NetworkVerb::Connect | NetworkVerb::ProveIdentity)
    ) {
        return matches!(
            &part.resource,
            ResourcePattern::Network(NetworkResourcePattern::SocketAddress { host, hostnames, .. })
                if host.parse::<IpAddr>().is_ok_and(|ip| canonical_ip_host(ip) == *host)
                    && hostnames.iter().all(|name| {
                        !name.ends_with('.') && *name == name.to_ascii_lowercase()
                    })
        );
    }
    if !resource_kind_fits(class, &part.resource) {
        return false;
    }
    match &part.resource {
        ResourcePattern::Text(text) => domain_text_fits(class, text),
        ResourcePattern::Filesystem(FilesystemResourcePattern::Path(path)) => {
            !path.segments.iter().any(|segment| {
                matches!(segment, FilesystemPathSegmentPattern::Literal(name) if name == "." || name == "..")
            })
        }
        _ => true,
    }
}

/// Whether the resource is of the kind that the class's grants name, or names no resource or
/// every value.
fn resource_kind_fits(class: Class, resource: &ResourcePattern) -> bool {
    use ResourcePattern as R;
    match (class, resource) {
        (_, R::Any | R::Empty)
        | (Class::Filesystem, R::Filesystem(_))
        | (Class::Network, R::Network(_))
        | (Class::Secret | Class::PrincipalSecret | Class::SharedConfig, R::Secret(_))
        | (Class::Tool, R::Tool(_))
        | (Class::Oplog, R::Oplog(_))
        | (Class::Kv, R::Kv(_))
        | (Class::Blob, R::Blob(_))
        | (Class::Rdbms, R::Rdbms(_))
        | (Class::Card, R::Card(_) | R::Pair(_)) => true,
        (
            Class::Filesystem
            | Class::Network
            | Class::Secret
            | Class::PrincipalSecret
            | Class::SharedConfig
            | Class::Tool
            | Class::Oplog
            | Class::Kv
            | Class::Blob
            | Class::Rdbms
            | Class::Card,
            _,
        ) => false,
        (_, resource) => matches!(resource, R::Text(_)),
    }
}

/// The directory, with the place of each agent that a part targets taken from that part.
struct Targets<'a> {
    directory: &'a dyn Directory,
    parts: &'a [Part],
}

impl Directory for Targets<'_> {
    fn golem_issuer(&self) -> &str {
        self.directory.golem_issuer()
    }

    fn account_path(&self, account_id: &AccountId) -> Option<AccountPath> {
        self.directory.account_path(account_id)
    }

    fn environment(&self, environment_id: &EnvironmentId) -> Option<EnvironmentPlace> {
        self.directory.environment(environment_id)
    }

    fn agent(&self, agent_id: &AgentId) -> Option<AgentPlace> {
        self.parts
            .iter()
            .find_map(|part| match &part.target {
                PartTarget::Agent {
                    agent_id: id,
                    place,
                    ..
                } if id == agent_id => Some(place.clone()),
                _ => None,
            })
            .or_else(|| self.directory.agent(agent_id))
    }

    fn entity_owner(&self, class: Class, entity: &EntityIdText) -> Option<EntityOwner> {
        self.directory.entity_owner(class, entity)
    }
}

/// Whether a card may be used by code that runs for the attributed invocation, or by no
/// invocation when `attributed` is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usability {
    Usable,
    /// A bound has ended, or the invocation that the card is confined to has its final outcome.
    Ended,
    /// The card is live, but it is confined to an invocation other than the attributed one.
    ConfinedElsewhere,
}

/// The lifetime and confinement check that every use of a card passes: exercising its grants,
/// deriving from it, attaching it, making a token from it, and carrying it in a call input or a
/// result. Inspecting a card and revoking it under one's own authority are not uses.
///
/// A card ends at its first ended bound: a time bound at its instant, an agent bound when the
/// agent has another lifetime or none, and an invocation bound at the invocation's final
/// outcome. An unresolved `self` bound gives nothing. A confined card ends at the final outcome
/// of its invocation, and only that invocation may use it. Every end is checked before the
/// confinement, so [`Usability::ConfinedElsewhere`] names a card that is otherwise live.
pub fn usable_here(
    card: &Card,
    attributed: Option<&InvocationRef>,
    now: Timestamp,
    observations: &dyn Observations,
) -> Result<Usability, ObservationError> {
    for bound in &card.bounds {
        let ended = match bound {
            Bound::Time(end) => now >= *end,
            Bound::Agent {
                agent_id,
                fingerprint,
            } => observations.agent_fingerprint(agent_id)? != Some(*fingerprint),
            Bound::Invocation(invocation) => observations.invocation_ended(invocation)?,
            Bound::SelfBound => true,
        };
        if ended {
            return Ok(Usability::Ended);
        }
    }
    Ok(match &card.confinement {
        None => Usability::Usable,
        Some(invocation) if observations.invocation_ended(invocation)? => Usability::Ended,
        Some(invocation) if attributed == Some(invocation) => Usability::Usable,
        Some(_) => Usability::ConfinedElsewhere,
    })
}

/// Whether the candidate can give authority at all: no tombstone on it or its ancestors, usable
/// by [`usable_here`] for `attributed`, every condition met by the trusted source address, and a
/// valid token. A confined card gives authority only from the wallet of its invocation, which
/// passes the invocation as `attributed`, and through a token: a token's presenter runs no code
/// of the invocation, and the token gives authority until the card ends.
fn is_usable(
    candidate: &Candidate<'_>,
    attributed: Option<&InvocationRef>,
    check: &Check<'_>,
    observations: &dyn Observations,
) -> Result<bool, EvaluationError> {
    let card = candidate.card;
    let source = match check.mode {
        Mode::Request { source } => source.map(|ip| ip.to_canonical()),
        Mode::Execution => None,
    };
    if card.revoked_at.is_some() {
        return Ok(false);
    }
    match (candidate.provenance, check.mode) {
        (Provenance::Token(_) | Provenance::Courtesy, Mode::Execution) => return Ok(false),
        (Provenance::Token(token), _) => {
            if token.card != card.id {
                return Err(EvaluationError::TokenCard);
            }
            let live = token.revoked_at.is_none()
                && token.expires_at.is_none_or(|end| check.now < end)
                && (token.source_networks.is_empty() || within(&token.source_networks, source))
                && match &token.session {
                    Some(session) => observations.session_valid(session)?,
                    None => true,
                };
            if !live {
                return Ok(false);
            }
        }
        _ => {}
    }
    for condition in &card.conditions {
        let Condition::SourceNetworks(networks) = condition;
        if !within(networks, source) {
            return Ok(false);
        }
    }
    match usable_here(card, attributed, check.now, observations)? {
        Usability::Usable => {}
        Usability::ConfinedElsewhere if matches!(candidate.provenance, Provenance::Token(_)) => {}
        Usability::Ended | Usability::ConfinedElsewhere => return Ok(false),
    }
    for id in std::iter::once(&card.id).chain(&card.ancestors) {
        if observations.revoked(id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn within(networks: &[SourceNetwork], source: Option<IpAddr>) -> bool {
    source.is_some_and(|ip| networks.iter().any(|network| network.0.contains(&ip)))
}

/// The verbs that a courtesy card never gives an anonymous caller.
fn withheld_from_anonymous(verb: Verb) -> bool {
    matches!(
        verb.class(),
        Class::Network | Class::Secret | Class::PrincipalSecret
    ) || verb == Verb::Application(ApplicationVerb::AssertIdentity)
}

/// The part as a grant for the principal alone, with its resource left out: the resource is a
/// request, which only [`resource_allows`] and [`resource_may_match`] compare.
fn request_grant(part: &Part, recipient: Recipient) -> Result<Grant, EvaluationError> {
    let owner = match &part.target {
        PartTarget::Account(path) => OwnerPattern::Account(AccountPattern::Exact(path.clone())),
        PartTarget::Environment(place) => OwnerPattern::Environment(exact_environment(place)),
        PartTarget::Agent { agent_id, .. } => OwnerPattern::Agent(*agent_id),
        PartTarget::AgentType(place) => OwnerPattern::AgentType {
            environment: exact_environment(&place.environment),
            agent_type: place.agent_type.clone(),
        },
        PartTarget::Tool {
            environment,
            tool_name,
        } => OwnerPattern::Tool {
            environment: exact_environment(environment),
            tool_name: tool_name.clone(),
        },
        PartTarget::Entity(id) => OwnerPattern::Entity(id.clone()),
    };
    let mut grant = Grant::new(
        part.verb.class(),
        owner,
        recipient,
        Some(part.verb),
        ResourcePattern::Any,
    )?;
    if let PartTarget::Agent {
        agent_id,
        fingerprint: Some(fingerprint),
        ..
    } = &part.target
    {
        grant.agent_fingerprints.insert(*agent_id, *fingerprint);
    }
    Ok(grant)
}

/// Whether one of `grants` definitely allows the part and none of `except` may remove it.
/// Every grant and exception is matched, so that an error in any of them denies.
fn allowed_by(
    grants: &[Grant],
    except: &[Grant],
    request: &Grant,
    part: &Part,
    directory: &dyn Directory,
    observations: &dyn Observations,
) -> Result<bool, EvaluationError> {
    let mut allowed = false;
    for grant in grants {
        if grant.reaches(request, directory)
            && resource_allows(grant.resource(), part, observations)?
        {
            allowed = true;
        }
    }
    let mut removed = false;
    for except in except {
        if except.may_remove(request, directory)
            && resource_may_match(except.resource(), part, observations)?
        {
            removed = true;
        }
    }
    Ok(allowed && !removed)
}

/// Whether a grant's resource allows every value that the requested resource may take. A
/// wildcard reaches a socket address only when the address is public.
fn resource_allows(
    grant: &ResourcePattern,
    part: &Part,
    observations: &dyn Observations,
) -> Result<bool, EvaluationError> {
    Ok(match (grant, &part.resource) {
        (ResourcePattern::Any, ResourcePattern::Network(target)) => {
            NetworkResourcePattern::Any.subsumes(target)
        }
        (ResourcePattern::Network(grant), ResourcePattern::Network(target)) => {
            grant.subsumes(target)
        }
        (
            ResourcePattern::Tool(ToolResourcePattern::Invocation(grant)),
            ResourcePattern::Tool(ToolResourcePattern::Request(target)),
        ) => grant.definitely_matches(target)?,
        (ResourcePattern::Card(named), ResourcePattern::Card(target)) => {
            revoke_reaches(named, target, part.verb, observations)?
        }
        (grant, target) => resource_contains(grant, target),
    })
}

/// Whether an exception's resource matches some value that the requested resource may take.
fn resource_may_match(
    except: &ResourcePattern,
    part: &Part,
    observations: &dyn Observations,
) -> Result<bool, EvaluationError> {
    Ok(match (except, &part.resource) {
        (
            _,
            ResourcePattern::Any
            | ResourcePattern::Tool(ToolResourcePattern::AnyInvocation)
            | ResourcePattern::Network(NetworkResourcePattern::Any),
        ) => true,
        (ResourcePattern::Network(except), ResourcePattern::Network(target)) => {
            except.denies(target)
        }
        (
            ResourcePattern::Tool(ToolResourcePattern::Invocation(except)),
            ResourcePattern::Tool(ToolResourcePattern::Request(target)),
        ) => except.possibly_matches(target)?,
        (ResourcePattern::Card(named), ResourcePattern::Card(target)) => {
            revoke_reaches(named, target, part.verb, observations)?
        }
        (except, target) => !resources_apart(except, target),
    })
}

/// Whether no value of the requested resource is a value of the exception's resource. Every
/// answer that the patterns cannot settle is `false`, so the exception removes the request.
/// Containment keeps its own, coarser answer in [`resources_disjoint`].
fn resources_apart(except: &ResourcePattern, target: &ResourcePattern) -> bool {
    use ResourcePattern as R;
    match (except, target) {
        (
            R::Kv(KvResourcePattern::StoreKey {
                store: a,
                key_pattern: x,
            }),
            R::Kv(KvResourcePattern::StoreKey {
                store: b,
                key_pattern: y,
            }),
        )
        | (
            R::Blob(BlobResourcePattern::BucketKey {
                bucket: a,
                key_pattern: x,
            }),
            R::Blob(BlobResourcePattern::BucketKey {
                bucket: b,
                key_pattern: y,
            }),
        ) => names_apart(a, b) || names_apart(x, y),
        (R::Secret(SecretResourcePattern::Key(a)), R::Secret(SecretResourcePattern::Key(b))) => {
            let glob = |segment: &SecretKeySegmentPattern| {
                matches!(segment, SecretKeySegmentPattern::GlobStar)
            };
            !a.segments.iter().any(glob)
                && !b.segments.iter().any(glob)
                && (a.segments.len() != b.segments.len()
                    || a.segments.iter().zip(&b.segments).any(|pair| {
                        matches!(
                            pair,
                            (SecretKeySegmentPattern::Literal(x), SecretKeySegmentPattern::Literal(y))
                                if x != y
                        )
                    }))
        }
        (
            R::Oplog(OplogResourcePattern::Range { start: s1, end: e1 }),
            R::Oplog(OplogResourcePattern::Range { start: s2, end: e2 }),
        ) => e1.unwrap_or(u64::MAX) < s2.unwrap_or(0) || e2.unwrap_or(u64::MAX) < s1.unwrap_or(0),
        (R::Rdbms(a), R::Rdbms(b)) => {
            let database = |pattern: &RdbmsResourcePattern| match pattern {
                RdbmsResourcePattern::Table { database, .. }
                | RdbmsResourcePattern::Database { database } => database.clone(),
            };
            names_apart(&database(a), &database(b))
                || matches!(
                    (a, b),
                    (
                        RdbmsResourcePattern::Table { schema: s1, table: t1, .. },
                        RdbmsResourcePattern::Table { schema: s2, table: t2, .. },
                    ) if names_apart(s1, s2) || names_apart(t1, t2)
                )
        }
        (R::Text(a), R::Text(b)) => names_apart(a, b),
        // An empty request names no resource, so no exception that names one reaches it. An
        // empty oplog request is the whole oplog and stays reachable.
        (R::Text(_), R::Empty) => true,
        (except, target) => resources_disjoint(except, target),
    }
}

/// Whether two names that may hold `*` wildcards can never be equal.
fn names_apart(a: &str, b: &str) -> bool {
    !a.contains('*') && !b.contains('*') && a != b
}

/// A card ID names that card. For `revoke` it also names every card whose ancestor list holds
/// it, because revoking a card ends its descendants.
fn revoke_reaches(
    named: &CardId,
    target: &CardId,
    verb: Verb,
    observations: &dyn Observations,
) -> Result<bool, EvaluationError> {
    Ok(named == target
        || (verb == Verb::Card(CardVerb::Revoke)
            && observations.ancestors(target)?.contains(named)))
}

use golem_rust::agentic::spawn_local;
use golem_rust::bindings::golem::agent::host::{RpcError, WasmRpc};
use golem_rust::golem_schema::CardId;
use golem_rust::permissions::{
    self, Bounds, Holder, Lifespan, PatternGrant, PermissionCard, PermissionError,
    PolymorphicPermissionCard, ScopeCard, Timestamp, WalletCard,
};
use golem_rust::{
    AgentId, FromSchema, GolemReflectError, IntoSchema, PromiseId, SchemaValue, agent_client,
    agent_definition, agent_implementation, await_promise, create_promise, decode_schema_value,
    encode_schema_value,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

fn encode_parameters(values: Vec<SchemaValue>) -> golem_rust::schema::wit::wire::SchemaValueTree {
    encode_schema_value(&SchemaValue::Record { fields: values })
        .expect("failed to encode RPC parameters")
}

/// Raw `golem:permissions` calls through this component's own bindings.
///
/// The typed `golem_rust::permissions` API never hands out a host handle or a
/// card id. These tests need both: a raw handle for the `golem:agent/host`
/// invocation variants that the typed clients never offer, and card ids to
/// report to the test harness.
mod raw {
    pub use crate::golem_host_api::gated_host_bindings::golem::permissions::{
        derive, inspect, revoke, types, wallet,
    };
    use golem_rust::Uuid;
    use golem_rust::golem_schema::CardId;
    use golem_rust::schema::wit::wire;

    pub use golem_rust::schema::wit::wire::PermissionCard as Card;
    pub use types::{PatternGrant, PermissionError, WalletCard};

    fn concrete(card: types::PersistentCard) -> Card {
        match card {
            types::PersistentCard::Concrete(card) => card,
            types::PersistentCard::Template(_) => panic!("expected a concrete card"),
        }
    }

    fn card_id(id: wire::CardId) -> CardId {
        CardId::new(Uuid::from(id.uuid))
    }

    pub async fn id(card: &Card) -> CardId {
        card_id(types::id(card).await)
    }

    pub async fn parents(card: &Card) -> Vec<CardId> {
        types::parents(card)
            .await
            .into_iter()
            .map(card_id)
            .collect()
    }

    pub async fn view(card: &Card) -> Result<types::CardView, PermissionError> {
        inspect::inspect_card(card).await
    }

    pub fn is_inspect_grant(grant: &types::PatternGrant) -> bool {
        grant.class == "card" && grant.verb == "inspect" && grant.resource_id == "*"
    }

    /// The cards of the caller's wallet with the kind that `self-wallet`
    /// labels each with: `concrete`, `template` or `scope`.
    pub async fn labelled_wallet() -> Vec<(&'static str, Card)> {
        wallet::self_wallet()
            .await
            .into_iter()
            .map(|card| match card {
                WalletCard::Concrete(card) => ("concrete", card),
                WalletCard::Template(card) => ("template", card),
                WalletCard::Scope(card) => ("scope", card),
            })
            .collect()
    }

    async fn wallet_cards() -> impl Iterator<Item = Card> {
        labelled_wallet().await.into_iter().map(|(_, card)| card)
    }

    /// The caller's initial card, which is the root of every card derived
    /// from the wallet.
    pub async fn template() -> Card {
        labelled_wallet()
            .await
            .into_iter()
            .find_map(|(kind, card)| (kind == "template").then_some(card))
            .expect("scope-card test parent is not installed")
    }

    async fn inspect_grant(card: &Card) -> types::PatternGrant {
        view(card)
            .await
            .expect("failed to inspect parent card")
            .lower_positive
            .into_iter()
            .find(is_inspect_grant)
            .expect("parent card does not grant card inspection")
    }

    pub async fn derive_scope_card() -> Card {
        let parent = template().await;
        let grant = inspect_grant(&parent).await;
        derive::derive_scope(
            vec![&parent],
            vec![grant],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("scope-card derivation failed")
    }

    pub async fn derive_scope(parents: &[&Card]) -> Result<Card, PermissionError> {
        derive::derive_scope(
            parents.to_vec(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .await
    }

    pub async fn derive_from_wallet() -> Card {
        let grant = inspect_grant(&template().await).await;
        concrete(
            derive::derive_from_wallet(vec![grant], Vec::new(), Vec::new(), Vec::new(), None)
                .await
                .expect("wallet card derivation failed"),
        )
    }

    pub async fn derive_child(parent: &Card) -> Card {
        let grant = inspect_grant(parent).await;
        concrete(
            derive::derive(
                parent,
                vec![grant],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("persistent card derivation failed"),
        )
    }

    /// Derives a child of `parent` that retains its card inspection only for `recipient`.
    pub async fn derive_child_for_recipient(parent: &Card, recipient: &str) -> Card {
        let grant = types::PatternGrant {
            recipient: recipient.to_string(),
            ..inspect_grant(parent).await
        };
        concrete(
            derive::derive(
                parent,
                vec![grant],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("recipient-restricted card derivation failed"),
        )
    }

    pub async fn install(card: Card, agent_id: golem_rust::AgentId) -> Result<(), PermissionError> {
        wallet::install_card(card, types::Holder::Agent((&agent_id).into())).await
    }

    pub async fn revoke(card: Card) -> Result<u32, PermissionError> {
        revoke::revoke_card(card).await
    }

    /// Derives a child of `parent` that retains its card inspection and lives for `lifespan`, an
    /// ISO-8601 duration.
    pub async fn derive_child_with_lifespan(parent: &Card, lifespan: Option<String>) -> Card {
        let grant = inspect_grant(parent).await;
        let lifespan = lifespan.map(|iso_8601| types::Duration { iso_8601 });
        concrete(
            derive::derive(
                parent,
                vec![grant],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                lifespan,
            )
            .await
            .expect("persistent card derivation failed"),
        )
    }

    /// Derives a card from the wallet that grants exactly `grants` in its lower bound.
    pub async fn derive_from_wallet_granting(
        grants: &[types::PatternGrant],
    ) -> Result<Card, PermissionError> {
        derive::derive_from_wallet(grants.to_vec(), Vec::new(), Vec::new(), Vec::new(), None)
            .await
            .map(concrete)
    }

    /// Derives a child of `parent` that retains none of its grants.
    pub async fn try_derive_empty_child(parent: &Card) -> Result<Card, PermissionError> {
        try_derive_empty_child_with_lifespan(parent, None).await
    }

    /// Derives a child of `parent` that retains none of its grants and lives for `lifespan`, an
    /// ISO-8601 duration.
    pub async fn try_derive_empty_child_with_lifespan(
        parent: &Card,
        lifespan: Option<String>,
    ) -> Result<Card, PermissionError> {
        let lifespan = lifespan.map(|iso_8601| types::Duration { iso_8601 });
        derive::derive(
            parent,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            lifespan,
        )
        .await
        .map(concrete)
    }

    pub fn error_kind(error: &PermissionError) -> &'static str {
        match error {
            PermissionError::NotPermitted(_) => "not-permitted",
            PermissionError::LowerBoundTooBroad(_) => "lower-bound-too-broad",
            PermissionError::UpperBoundTooBroad(_) => "upper-bound-too-broad",
            PermissionError::WalletMultiSourceRequired(_) => "wallet-multi-source-required",
            PermissionError::CardRevoked(_) => "card-revoked",
            PermissionError::CardExpired(_) => "card-expired",
            PermissionError::InstallRecipientMismatch(_) => "install-recipient-mismatch",
            PermissionError::UnknownResourceClass(_) => "unknown-resource-class",
            PermissionError::InvalidPattern(_) => "invalid-pattern",
            PermissionError::InvalidVerb(_) => "invalid-verb",
            PermissionError::InvalidOwner(_) => "invalid-owner",
            PermissionError::InvalidRecipient(_) => "invalid-recipient",
        }
    }

    /// `ok`, or the kind of the permission error.
    pub fn outcome<T>(result: &Result<T, PermissionError>) -> String {
        match result {
            Ok(_) => "ok".to_string(),
            Err(error) => error_kind(error).to_string(),
        }
    }

    /// `ok`, or the kind and the text of the permission error.
    pub fn outcome_with_text<T>(result: &Result<T, PermissionError>) -> String {
        match result {
            Ok(_) => "ok".to_string(),
            Err(error) => format!("{}: {error:?}", error_kind(error)),
        }
    }

    pub async fn wallet_card(card_id: &CardId) -> Option<Card> {
        for card in wallet_cards().await {
            if &id(&card).await == card_id {
                return Some(card);
            }
        }
        None
    }

    /// The wallet cards derived from `root`, such as a scope card lent to
    /// this invocation by an agent whose initial card is `root`.
    pub async fn children_of(root: &CardId) -> Vec<Card> {
        let mut children = Vec::new();
        for card in wallet_cards().await {
            if parents(&card).await.contains(root) {
                children.push(card);
            }
        }
        children
    }
}

/// The agent's initial card, a template card.
async fn parent_card() -> PolymorphicPermissionCard {
    permissions::wallet()
        .await
        .into_iter()
        .find_map(|card| match card {
            WalletCard::Template(card) => Some(card),
            _ => None,
        })
        .expect("scope-card test parent is not installed")
}

fn is_inspect_grant(grant: &PatternGrant) -> bool {
    grant.class == "card" && grant.verb == "inspect" && grant.resource_id == "*"
}

async fn retained_inspect_grant(card: &PolymorphicPermissionCard) -> PatternGrant {
    card.inspect()
        .await
        .expect("failed to inspect parent card")
        .lower_positive
        .into_iter()
        .find(is_inspect_grant)
        .expect("parent card does not grant card inspection")
}

fn lower_positive(grant: PatternGrant) -> Bounds {
    Bounds {
        lower_positive: vec![grant],
        ..Bounds::default()
    }
}

async fn derive_scope_card() -> ScopeCard {
    let parent = parent_card().await;
    let grant = retained_inspect_grant(&parent).await;
    permissions::derive_scope(&[(&parent).into()], &lower_positive(grant))
        .await
        .expect("scope-card derivation failed")
}

async fn derive_persistent_card_from_wallet() -> PermissionCard {
    let parent = parent_card().await;
    let grant = retained_inspect_grant(&parent).await;
    let permissions::PersistentCard::Concrete(card) =
        permissions::derive_from_wallet(&lower_positive(grant), None)
            .await
            .expect("wallet card derivation failed")
    else {
        panic!("expected a concrete card");
    };
    card
}

async fn wallet_card(card_id: &permissions::CardId) -> Option<WalletCard> {
    for card in permissions::wallet().await {
        if &card.id().await == card_id {
            return Some(card);
        }
    }
    None
}

fn agent_holder(agent_id: AgentId) -> Holder {
    Holder::Agent(agent_id)
}

/// Observes the scope card `scope_card_id` in this agent's wallet: whether
/// it is present, names `root_card_id` as its parent, and grants only card
/// inspection.
async fn scope_card_observation(
    scope_card_id: &CardId,
    root_card_id: &CardId,
) -> (bool, bool, bool) {
    let Some(card) = raw::wallet_card(scope_card_id).await else {
        return (false, false, false);
    };
    (
        true,
        raw::parents(&card).await.contains(root_card_id),
        grants_only_inspection(&card).await,
    )
}

async fn grants_only_inspection(card: &raw::Card) -> bool {
    raw::view(card).await.is_ok_and(|view| {
        view.lower_positive.len() == 1
            && raw::is_inspect_grant(&view.lower_positive[0])
            && view.lower_negative.is_empty()
            && view.upper_positive.is_empty()
            && view.upper_negative.is_empty()
    })
}

/// Observes a scope card lent to this invocation by an agent whose initial
/// card is `root_card_id`: whether this agent's wallet lists it, whether it
/// grants only card inspection, and its id.
async fn lent_scope_card_observation(root_card_id: &CardId) -> (bool, bool, Option<CardId>) {
    match raw::children_of(root_card_id).await.first() {
        Some(card) => (
            true,
            grants_only_inspection(card).await,
            Some(raw::id(card).await),
        ),
        None => (false, false, None),
    }
}

async fn scope_card_rpc(target: String) -> WasmRpc {
    WasmRpc::upsert(
        "ScopeCardAgent".into(),
        encode_parameters(vec![target.to_value()]),
    )
    .await
    .expect("failed to create the RPC client")
}

fn decode_scope_observation(
    value: golem_rust::schema::wit::wire::SchemaValueTree,
) -> (bool, bool, bool) {
    let value = decode_schema_value(value).expect("failed to decode scope-card observation");
    <(bool, bool, bool) as FromSchema>::from_value(&value).expect("invalid scope-card observation")
}

#[agent_definition(serial = true)]
pub trait ScopeCardAgent {
    fn new(name: String) -> Self;

    async fn invoke_and_await_scope(&self, target: String) -> (bool, bool, bool, CardId);

    async fn invoke_scope_after_promise(
        &self,
        target: String,
        release: PromiseId,
    ) -> (bool, bool, CardId);

    async fn repeated_scope_inspection_through_default_scope_card(
        &self,
        target: String,
        repetitions: u32,
    ) -> bool;

    async fn persistent_scope_is_denied(&self, target: String) -> bool;

    async fn inspect_scope(
        &self,
        scope_card_id: CardId,
        root_card_id: CardId,
    ) -> (bool, bool, bool);

    /// Observes a scope card lent to this invocation by an agent whose
    /// initial card is `root_card_id`; see [`lent_scope_card_observation`].
    async fn inspect_lent_scope(&self, root_card_id: CardId) -> (bool, bool, Option<CardId>);

    async fn create_release_promise(&self) -> PromiseId;

    async fn await_release(&self, release: PromiseId) -> bool;

    async fn inspect_scope_after_promise(
        &self,
        scope_card_id: CardId,
        root_card_id: CardId,
        release: PromiseId,
    ) -> (bool, bool);

    async fn derive_and_install_chain(
        &self,
        caller_agent_id: AgentId,
        target_agent_id: AgentId,
    ) -> (CardId, CardId);

    async fn derive_and_install_after_promise(
        &self,
        target_agent_id: AgentId,
        release: PromiseId,
    ) -> CardId;

    async fn derive_before_promise(&self, release: PromiseId) -> CardId;

    async fn derive_tool_cards_before_promise(
        &self,
        owner: String,
        release: PromiseId,
    ) -> Vec<String>;

    async fn derive_from_wallet_denial(&self) -> Option<String>;

    /// Derives a child of the template card, a card from the wallet and a scope card from the
    /// template card, each with only a filesystem read grant of `owner` on `path`, and returns
    /// each outcome: `ok`, or the kind and the text of the permission error.
    async fn derive_filesystem_reads(&self, owner: String, path: String) -> Vec<String>;

    async fn wallet_card_count(&self) -> u32;

    /// Reads the wallet `reads` times with no other host call between the
    /// reads, keeps the card count of each read in agent state and returns
    /// them.
    async fn remember_wallet_card_counts(&self, reads: u32) -> Vec<u64>;

    /// Reads the wallet version `reads` times with no other host call between
    /// the reads, keeps the generation of each read in agent state and returns
    /// them.
    async fn remember_wallet_generations(&self, reads: u32) -> Vec<u64>;

    /// The observations kept by the last `remember_wallet_*` call.
    fn remembered_wallet_observations(&self) -> Vec<u64>;

    /// Makes the card operation `operation` twice and keeps the outcome of each call in agent
    /// state: `ok`, or the kind of the permission error. Between the two calls the agent only logs
    /// `CARD_DECISION_GAP_MARKER`, so no recorded entry separates the two calls. `install-card`
    /// inspects and then installs cards restricted to a foreign recipient on `target_agent_id`.
    async fn remember_card_decisions_around_gap(
        &self,
        operation: String,
        target_agent_id: AgentId,
    ) -> Vec<String>;

    /// The outcomes kept by the last `remember_card_decisions_around_gap` call.
    fn remembered_card_decisions(&self) -> Vec<String>;

    async fn authorize_repeatedly(&self, repetitions: u32) -> bool;

    async fn inspect_repeatedly(&self, repetitions: u32) -> bool;

    async fn revoke_card_by_id(&self, card_id: CardId) -> u32;

    async fn revoke_card_after_promise_is_denied(
        &self,
        card_id: CardId,
        release: PromiseId,
    ) -> bool;

    async fn has_card(&self, card_id: CardId) -> bool;

    /// Runs the shared permission-card scenario through the typed API and
    /// returns each named check with its outcome.
    async fn typed_card_scenario(
        &self,
        caller_agent_id: AgentId,
        target_agent_id: AgentId,
        target_name: String,
        mismatched_recipient: String,
    ) -> Vec<(String, bool)>;

    /// Uses a card after it was moved out by decoding; must trap.
    async fn use_moved_card(&self) -> String;

    /// Derives a scope card, keeps it in agent state together with a client
    /// whose default scope card it is, and returns whether a call through
    /// that client observed it.
    async fn keep_scope_card(&self, target: String) -> bool;

    /// Uses the scope card kept by `keep_scope_card` in a later invocation.
    async fn stale_scope_card_observations(&self, target: String) -> Vec<(String, bool)>;

    /// Lends a scope card that grants only the read of [`LENT_ENV`] by the
    /// agents of the environment `env_owner` to a `SealedScopeAgent`
    /// (`sealed`) or a `ScopeCardAgent` target. Returns the target's
    /// [`lent_scope_observation`], whether requesting the inspected template
    /// grant, which has an owner slot, is an invalid pattern, and the id of
    /// this agent's initial card.
    async fn lend_env_scope(
        &self,
        target: String,
        sealed: bool,
        env_owner: String,
    ) -> (Option<CardId>, Option<String>, bool, CardId);

    /// The id of a scope card lent by an agent whose initial card is
    /// `root_card_id`, if the wallet lists it, and the value of [`LENT_ENV`]
    /// visible to this agent.
    async fn lent_scope_observation(
        &self,
        root_card_id: CardId,
    ) -> (Option<CardId>, Option<String>);

    /// Lends a scope card to a `SealedScopeAgent` target, which lists it;
    /// see `SealedScopeAgent::observe_lent_scope`.
    async fn lend_scope_to_observer(&self, target: String) -> (bool, bool);

    /// Lends a scope card to a `SharedScopeAgent` target, which lists it;
    /// see `SharedScopeAgent::observe_lent_scope`.
    async fn lend_scope_to_shared_observer(&self, target: String) -> (bool, bool);

    /// This agent's wallet; see [`labelled_wallet`].
    async fn labelled_wallet(&self) -> LabelledWallet;

    /// Lends a scope card derived from this agent's initial card to the
    /// `ScopeCardAgent` `target` and returns the target's
    /// [`labelled_wallet`] during that call.
    async fn lend_scope_to_wallet_lister(&self, target: String) -> LabelledWallet;

    /// Lends a scope card derived from this agent's initial card to the
    /// `ScopeCardAgent` `target` and returns what the target's
    /// `observe_lent_scope_around_return` observed before it returned.
    async fn lend_scope_around_return(&self, target: String) -> Option<CardId>;

    /// Returns the id of the scope card lent to this invocation by an agent
    /// whose initial card is `root_card_id`, as the wallet lists it before the
    /// method returns. Background work that becomes ready only when the method
    /// returns lists it again, and keeps what it saw in agent state.
    async fn observe_lent_scope_around_return(&self, root_card_id: CardId) -> Option<CardId>;

    async fn upsert_before_return(
        &self,
        witness: String,
        begin: PromiseId,
        discard: PromiseId,
    ) -> Option<Result<(), String>>;

    /// What the background work of each `observe_lent_scope_around_return`
    /// listed after its method returned.
    fn lent_scope_observations_after_return(&self) -> Vec<Option<CardId>>;

    /// Lends a scope card derived from this agent's initial card to the
    /// `ScopeCardAgent` `target`'s `use_lent_scope_handles_around_return`,
    /// which uses it towards the `ScopeCardAgent` `witness`, and returns the
    /// checks that method made before it returned.
    async fn lend_scope_for_handle_use(
        &self,
        target: String,
        witness: String,
    ) -> Vec<(String, bool)>;

    /// Lends the scope card lent to this invocation, and a scope card derived
    /// from it, to `witness`, and returns whether each step was permitted.
    /// Background work that becomes ready only when the method returns uses
    /// the same handles again and lends a scope card derived from this
    /// agent's own wallet; it keeps its checks in agent state.
    async fn use_lent_scope_handles_around_return(&self, witness: String) -> Vec<(String, bool)>;

    /// The checks of the background work of each
    /// `use_lent_scope_handles_around_return`.
    fn lent_scope_handle_checks_after_return(&self) -> Vec<Vec<(String, bool)>>;

    /// Derives a scope card from the concrete wallet card that expires at
    /// `root_expiry` and the initial card, lends it to the `ScopeCardAgent`
    /// `target`'s `hold_lent_scope_through_drain`, and returns the promise that
    /// method returned.
    async fn lend_scope_held_through_drain(
        &self,
        target: String,
        witness: String,
        witness_release: PromiseId,
        root_expiry: Expiry,
    ) -> PromiseId;

    /// Returns a promise that background work, which becomes ready only when
    /// the method returns, awaits: the invocation's lent scope card stays
    /// installed, hidden by the return, until the drain ends. After the
    /// promise, the background work records whether the wallet lists the lent
    /// scope card, waits in an awaited call of the
    /// `ScopeCardAgent` `witness`'s `await_release` of `witness_release`, then
    /// inspects the initial card that the method listed.
    async fn hold_lent_scope_through_drain(
        &self,
        witness: String,
        witness_release: PromiseId,
    ) -> PromiseId;

    /// Derives a scope card and lends it to the `ScopeCardAgent` `target`.
    /// The parents are, in this order, the concrete wallet cards that expire
    /// at `parent_expiries`, then the initial card. Returns the earliest of
    /// `parent_expiries`, the expiry of the scope card, and the target's
    /// [`lent_scope_expiry`].
    async fn expiring_scope_expiries(
        &self,
        target: String,
        parent_expiries: Vec<Expiry>,
    ) -> (Option<Expiry>, Option<Expiry>, (bool, Option<Expiry>));

    /// Whether the typed wallet lists a scope card lent to this invocation,
    /// and the expiry of that scope card.
    async fn lent_scope_expiry(&self) -> (bool, Option<Expiry>);

    /// Derives a card from the wallet and a child of it that lives for `child_lifespan`, an
    /// ISO-8601 duration, and keeps both handles in agent state. Returns the ids of the parent
    /// and the child.
    async fn keep_derived_cards(&self, child_lifespan: Option<String>) -> (CardId, CardId);

    /// Revokes the kept parent card and returns the number of revoked cards.
    async fn revoke_kept_parent(&self) -> u32;

    /// Uses the kept child as `inspect-card` and as the parent of `derive`, and returns the
    /// outcome of each: `ok`, or the kind of the permission error.
    async fn use_kept_child(&self) -> Vec<String>;

    /// Installs the kept child on `target_agent_id` and returns the outcome.
    async fn install_kept_child(&self, target_agent_id: AgentId) -> String;

    /// The id of the kept child, read through the `id` accessor.
    async fn kept_child_id(&self) -> CardId;

    /// Derives a child of the kept child that lives for `lifespan`, an ISO-8601 duration, and
    /// returns the outcome.
    async fn derive_from_kept_child(&self, lifespan: Option<String>) -> String;

    /// Derives a child of the wallet card `card_id` and returns the outcome.
    async fn derive_from_wallet_card(&self, card_id: CardId) -> String;

    /// Derives a card from the wallet and sends it to the `ScopeCardAgent` `target`, which
    /// uses it; returns the outcomes that `use_received_card` reports.
    async fn send_derived_card(&self, target: String) -> Vec<String>;

    /// Uses a received card as `inspect` and as the parent of `derive`, and returns the outcome
    /// of each.
    async fn use_received_card(&self, card: PermissionCard) -> Vec<String>;

    async fn derive_and_install_template(
        &self,
        target_agent_id: AgentId,
        source: String,
    ) -> (CardId, CardId, Vec<(String, bool)>);

    async fn installed_template_grants(&self) -> Vec<(CardId, Vec<CardId>, String)>;

    /// Lends a scope card derived from this agent's initial card to the `SharedScopeAgent`
    /// `target`'s `hold_lent_scope`, and returns when that method returns.
    async fn lend_scope_to_shared(&self, target: String, witness: String, release: PromiseId);

    /// Lends a scope card that grants only the read of [`LENT_ENV`] by the agents of the
    /// environment `env_owner` to the `SharedScopeAgent` `target`'s `wake_scope_user`, and
    /// returns what that method returns.
    async fn lend_env_scope_to_waker(
        &self,
        target: String,
        witness: String,
        env_owner: String,
    ) -> (Vec<(String, bool)>, Vec<(String, bool)>);
}

/// The cards that `keep_derived_cards` keeps across invocations.
#[derive(Default)]
struct KeptCards {
    parent: Option<raw::Card>,
    child: Option<Rc<raw::Card>>,
}

fn typed_outcome<T>(result: &Result<T, PermissionError>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(PermissionError::CardRevoked(_)) => "card-revoked".to_string(),
        Err(PermissionError::CardExpired(_)) => "card-expired".to_string(),
        Err(PermissionError::NotPermitted(_)) => "not-permitted".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// The cards of a wallet as the raw `self-wallet` labels them, each with its
/// id and parents, and the kinds the typed `permissions::wallet` reports for
/// the same wallet, in order.
type LabelledWallet = (Vec<(String, CardId, Vec<CardId>)>, Vec<String>);

/// A card expiry as seconds and nanoseconds since the Unix epoch.
type Expiry = (i64, u32);

async fn labelled_wallet() -> LabelledWallet {
    let mut listed = Vec::new();
    for (kind, card) in raw::labelled_wallet().await {
        listed.push((
            kind.to_string(),
            raw::id(&card).await,
            raw::parents(&card).await,
        ));
    }
    let typed_kinds = permissions::wallet()
        .await
        .iter()
        .map(|card| {
            match card {
                WalletCard::Concrete(_) => "concrete",
                WalletCard::Template(_) => "template",
                WalletCard::Scope(_) => "scope",
            }
            .to_string()
        })
        .collect();
    (listed, typed_kinds)
}

fn expiry(timestamp: Timestamp) -> Expiry {
    (timestamp.seconds, timestamp.nanoseconds)
}

/// A method-only client of `ScopeCardAgent`, whose awaited calls return RPC
/// errors instead of trapping.
#[agent_client]
pub trait ScopeCardInspector {
    fn inspect_lent_scope(&self, root_card_id: CardId) -> (bool, bool, Option<CardId>);
}

/// A scope card kept across invocations, with the client whose default it is
/// and its accessor values at the time it was derived.
struct KeptScopeCard {
    scope_card: ScopeCard,
    client: ScopeCardInspectorClient,
    /// A scope card derived through the raw bindings in the same invocation,
    /// for the raw awaited call.
    raw_scope_card: raw::Card,
    root_card_id: CardId,
    id: permissions::CardId,
    parents: Vec<permissions::CardId>,
    expires_at: Option<permissions::Timestamp>,
}

pub struct ScopeCardAgentImpl {
    _name: String,
    kept_scope_card: RefCell<Option<KeptScopeCard>>,
    wallet_observations: RefCell<Vec<u64>>,
    card_decisions: RefCell<Vec<String>>,
    kept_cards: RefCell<KeptCards>,
    lent_scope_after_return: Rc<RefCell<Vec<Option<CardId>>>>,
    lent_handle_checks_after_return: Rc<RefCell<Vec<HandleChecks>>>,
}

/// Named checks of scope-card handle uses, each with whether it held.
type HandleChecks = Vec<(String, bool)>;

/// Lends `card` to the `ScopeCardAgent` `witness` on a raw awaited call.
async fn lend_to_witness(witness: &str, card: &raw::Card) -> Result<(), RpcError> {
    let card_id = raw::id(card).await;
    scope_card_rpc(witness.to_string())
        .await
        .invoke_and_await(
            "inspect_scope".to_string(),
            encode_parameters(vec![card_id.to_value(), card_id.to_value()]),
            Some(card),
        )
        .await
        .map(|_| ())
}

/// A one-shot signal between a method and its background work: the method
/// opens it as its last step, so the background work waiting for it runs only
/// after the method returned.
#[derive(Clone, Default)]
struct ReturnGate(Rc<RefCell<(bool, Option<Waker>)>>);

impl ReturnGate {
    fn open(&self) {
        let mut state = self.0.borrow_mut();
        state.0 = true;
        if let Some(waker) = state.1.take() {
            waker.wake();
        }
    }

    async fn opened(&self) {
        std::future::poll_fn(|cx| {
            let mut state = self.0.borrow_mut();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

/// Makes the card operation `decide` twice. Between the two calls it only logs
/// `CARD_DECISION_GAP_MARKER`, so no recorded entry separates the two calls.
async fn card_decisions_around_gap(mut decide: impl AsyncFnMut() -> String) -> Vec<String> {
    let first = decide().await;
    golem_rust::bindings::wasi::logging::logging::log(
        golem_rust::bindings::wasi::logging::logging::Level::Info,
        "",
        CARD_DECISION_GAP_MARKER,
    );
    let second = decide().await;
    vec![first, second]
}

impl ScopeCardAgentImpl {
    fn kept_child(&self) -> Rc<raw::Card> {
        self.kept_cards
            .borrow()
            .child
            .clone()
            .expect("no kept child card")
    }
}

/// A recipient that no agent of the test environment matches, so installing a card restricted to
/// it on any agent is a recipient mismatch.
const CARD_DECISION_FOREIGN_RECIPIENT: &str = "nobody@example.com/*/*/*/*";

/// The message that `remember_card_decisions_around_gap` logs between its two calls.
const CARD_DECISION_GAP_MARKER: &str = "card-decision-gap";

#[agent_implementation]
impl ScopeCardAgent for ScopeCardAgentImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            kept_scope_card: RefCell::new(None),
            wallet_observations: RefCell::new(Vec::new()),
            card_decisions: RefCell::new(Vec::new()),
            kept_cards: RefCell::new(KeptCards::default()),
            lent_scope_after_return: Rc::default(),
            lent_handle_checks_after_return: Rc::default(),
        }
    }

    async fn invoke_and_await_scope(&self, target: String) -> (bool, bool, bool, CardId) {
        let scope_card = raw::derive_scope_card().await;
        let scope_card_id = raw::id(&scope_card).await;
        let root_card_id = raw::id(&raw::template().await).await;
        let invocation = scope_card_rpc(target)
            .await
            .invoke_and_await(
                "inspect_scope".to_string(),
                encode_parameters(vec![scope_card_id.to_value(), root_card_id.to_value()]),
                Some(&scope_card),
            )
            .await
            .expect("scope-card invoke-and-await failed");
        let (present, parent_matches, inspect_matches) = decode_scope_observation(
            invocation
                .result
                .expect("scope-card observation result is missing"),
        );
        (present, parent_matches, inspect_matches, scope_card_id)
    }

    async fn invoke_scope_after_promise(
        &self,
        target: String,
        release: PromiseId,
    ) -> (bool, bool, CardId) {
        let scope_card = raw::derive_scope_card().await;
        let scope_card_id = raw::id(&scope_card).await;
        let root_card_id = raw::id(&raw::template().await).await;
        let invocation = scope_card_rpc(target)
            .await
            .invoke_and_await(
                "inspect_scope_after_promise".to_string(),
                encode_parameters(vec![
                    scope_card_id.to_value(),
                    root_card_id.to_value(),
                    release.to_value(),
                ]),
                Some(&scope_card),
            )
            .await
            .expect("replay scope-card invocation failed");
        let value = decode_schema_value(
            invocation
                .result
                .expect("replay observation result is missing"),
        )
        .expect("failed to decode replay observation");
        let (before, after) =
            <(bool, bool) as FromSchema>::from_value(&value).expect("invalid replay observation");
        (before, after, scope_card_id)
    }

    async fn repeated_scope_inspection_through_default_scope_card(
        &self,
        target: String,
        repetitions: u32,
    ) -> bool {
        let scope_card = derive_scope_card().await;
        let mut client = ScopeCardAgentClient::upsert(target).await;
        client.set_default_scope_card(&scope_card);
        client.inspect_repeatedly(repetitions).await
    }

    async fn persistent_scope_is_denied(&self, target: String) -> bool {
        let parent = raw::template().await;
        matches!(
            scope_card_rpc(target)
                .await
                .invoke_and_await(
                    "inspect_scope".to_string(),
                    encode_parameters(vec![]),
                    Some(&parent),
                )
                .await,
            Err(RpcError::Denied(_))
        )
    }

    async fn inspect_scope(
        &self,
        scope_card_id: CardId,
        root_card_id: CardId,
    ) -> (bool, bool, bool) {
        scope_card_observation(&scope_card_id, &root_card_id).await
    }

    async fn inspect_lent_scope(&self, root_card_id: CardId) -> (bool, bool, Option<CardId>) {
        lent_scope_card_observation(&root_card_id).await
    }

    async fn create_release_promise(&self) -> PromiseId {
        create_promise().await
    }

    async fn await_release(&self, release: PromiseId) -> bool {
        await_promise(&release).await;
        true
    }

    async fn inspect_scope_after_promise(
        &self,
        scope_card_id: CardId,
        root_card_id: CardId,
        release: PromiseId,
    ) -> (bool, bool) {
        let before = scope_card_observation(&scope_card_id, &root_card_id)
            .await
            .0;
        await_promise(&release).await;
        let after = scope_card_observation(&scope_card_id, &root_card_id)
            .await
            .0;
        (before, after)
    }

    async fn derive_and_install_chain(
        &self,
        caller_agent_id: AgentId,
        target_agent_id: AgentId,
    ) -> (CardId, CardId) {
        let parent = raw::derive_from_wallet().await;
        let child = raw::derive_child(&parent).await;
        let parent_id = raw::id(&parent).await;
        let child_id = raw::id(&child).await;
        raw::install(child, target_agent_id)
            .await
            .expect("failed to install derived card");
        raw::install(parent, caller_agent_id)
            .await
            .expect("failed to install parent card");
        (parent_id, child_id)
    }

    async fn derive_and_install_after_promise(
        &self,
        target_agent_id: AgentId,
        release: PromiseId,
    ) -> CardId {
        let card = raw::derive_from_wallet().await;
        let id = raw::id(&card).await;
        await_promise(&release).await;
        raw::install(card, target_agent_id)
            .await
            .expect("failed to install replayed card");
        id
    }

    async fn derive_before_promise(&self, release: PromiseId) -> CardId {
        let card = raw::derive_from_wallet().await;
        let id = raw::id(&card).await;
        await_promise(&release).await;
        id
    }

    async fn derive_tool_cards_before_promise(
        &self,
        owner: String,
        release: PromiseId,
    ) -> Vec<String> {
        let grant =
            |resource: &str| PatternGrant::new("tool", owner.clone(), "*", "invoke", resource);
        let parent = parent_card().await;
        let bounds = Bounds {
            lower_positive: vec![grant(". -p=**")],
            lower_negative: vec![grant(". -p=/private/**")],
            upper_positive: vec![grant(". -p=**")],
            upper_negative: vec![grant(". -p=/private/**")],
        };
        let concrete_parent = permissions::derive_from_wallet(&lower_positive(grant("*")), None)
            .await
            .unwrap();
        let explicit = concrete_parent.derive(&bounds, None).await.unwrap();
        let wallet = permissions::derive_from_wallet(&bounds, None)
            .await
            .unwrap();
        let scope = permissions::derive_scope(&[(&parent).into()], &bounds)
            .await
            .unwrap();
        let mut resources = Vec::new();
        for view in [
            explicit.inspect().await.unwrap(),
            wallet.inspect().await.unwrap(),
            scope.inspect().await.unwrap(),
        ] {
            for grants in [
                view.lower_positive,
                view.lower_negative,
                view.upper_positive,
                view.upper_negative,
            ] {
                resources.extend(grants.into_iter().map(|grant| grant.resource_id));
            }
        }
        await_promise(&release).await;
        resources
    }

    async fn derive_filesystem_reads(&self, owner: String, path: String) -> Vec<String> {
        let grant = raw::PatternGrant {
            class: "filesystem".to_string(),
            owner,
            recipient: "*".to_string(),
            verb: "read".to_string(),
            resource_id: path,
        };
        let template = raw::template().await;
        let explicit = raw::derive::derive(
            &template,
            vec![grant.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await
        .map(|_| ());
        let wallet = raw::derive::derive_from_wallet(
            vec![grant.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await
        .map(|_| ());
        let scope = raw::derive::derive_scope(
            vec![&template],
            vec![grant],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .map(|_| ());
        [explicit, wallet, scope]
            .iter()
            .map(raw::outcome_with_text)
            .collect()
    }

    async fn derive_from_wallet_denial(&self) -> Option<String> {
        let grant = PatternGrant::new("card", "*", "*", "inspect", "*");
        permissions::derive_from_wallet(&lower_positive(grant), None)
            .await
            .err()
            .map(|error| format!("{error:?}"))
    }

    async fn wallet_card_count(&self) -> u32 {
        permissions::wallet().await.len() as u32
    }

    async fn remember_wallet_card_counts(&self, reads: u32) -> Vec<u64> {
        let mut counts = Vec::new();
        for _ in 0..reads {
            counts.push(permissions::wallet().await.len() as u64);
        }
        *self.wallet_observations.borrow_mut() = counts.clone();
        counts
    }

    async fn remember_wallet_generations(&self, reads: u32) -> Vec<u64> {
        let mut generations = Vec::new();
        for _ in 0..reads {
            generations.push(permissions::wallet_version().await.generation);
        }
        *self.wallet_observations.borrow_mut() = generations.clone();
        generations
    }

    fn remembered_wallet_observations(&self) -> Vec<u64> {
        self.wallet_observations.borrow().clone()
    }

    async fn remember_card_decisions_around_gap(
        &self,
        operation: String,
        target_agent_id: AgentId,
    ) -> Vec<String> {
        let outcomes = match operation.as_str() {
            "derive-scope" => {
                let scope = raw::derive_scope_card().await;
                card_decisions_around_gap(async || {
                    raw::outcome(&raw::derive_scope(&[&scope]).await)
                })
                .await
            }
            "inspect-card" => {
                let template = raw::template().await;
                card_decisions_around_gap(async || raw::outcome(&raw::view(&template).await)).await
            }
            "derive" => {
                let template = raw::template().await;
                card_decisions_around_gap(async || {
                    raw::outcome(&raw::try_derive_empty_child(&template).await)
                })
                .await
            }
            "derive-from-wallet" => {
                let grants = ["inspect", "derive"].map(|verb| raw::PatternGrant {
                    class: "card".to_string(),
                    owner: "*".to_string(),
                    recipient: "*".to_string(),
                    verb: verb.to_string(),
                    resource_id: "*".to_string(),
                });
                card_decisions_around_gap(async || {
                    raw::outcome(&raw::derive_from_wallet_granting(&grants).await)
                })
                .await
            }
            "install-card" => {
                let template = raw::template().await;
                let mut cards = vec![
                    raw::derive_child_for_recipient(&template, CARD_DECISION_FOREIGN_RECIPIENT)
                        .await,
                    raw::derive_child_for_recipient(&template, CARD_DECISION_FOREIGN_RECIPIENT)
                        .await,
                ];
                card_decisions_around_gap(async || {
                    let card = cards.remove(0);
                    // The inspection applies a pending card event at its authority boundary,
                    // before any recorded entry of this call.
                    raw::view(&card)
                        .await
                        .expect("failed to inspect the card to install");
                    raw::outcome(&raw::install(card, target_agent_id.clone()).await)
                })
                .await
            }
            operation => panic!("unknown card operation {operation}"),
        };
        *self.card_decisions.borrow_mut() = outcomes.clone();
        outcomes
    }

    fn remembered_card_decisions(&self) -> Vec<String> {
        self.card_decisions.borrow().clone()
    }

    async fn authorize_repeatedly(&self, repetitions: u32) -> bool {
        let parent = parent_card().await;
        let grant = retained_inspect_grant(&parent).await;
        for _ in 0..repetitions {
            if parent.inspect().await.is_err()
                || permissions::derive_from_wallet(&lower_positive(grant.clone()), None)
                    .await
                    .is_err()
            {
                return false;
            }
        }
        true
    }

    async fn inspect_repeatedly(&self, repetitions: u32) -> bool {
        let parent = parent_card().await;
        for _ in 0..repetitions {
            if parent.inspect().await.is_err() {
                return false;
            }
        }
        true
    }

    async fn revoke_card_by_id(&self, card_id: CardId) -> u32 {
        raw::revoke(
            raw::wallet_card(&card_id)
                .await
                .expect("card to revoke is not installed"),
        )
        .await
        .expect("card revocation failed")
    }

    async fn revoke_card_after_promise_is_denied(
        &self,
        card_id: CardId,
        release: PromiseId,
    ) -> bool {
        let card = raw::wallet_card(&card_id)
            .await
            .expect("card to revoke is not installed");
        await_promise(&release).await;
        raw::revoke(card).await.is_err()
    }

    async fn has_card(&self, card_id: CardId) -> bool {
        raw::wallet_card(&card_id).await.is_some()
    }

    async fn derive_and_install_template(
        &self,
        target_agent_id: AgentId,
        source: String,
    ) -> (CardId, CardId, Vec<(String, bool)>) {
        let grant = |owner: &str, resource: &str| raw::PatternGrant {
            class: "env".to_string(),
            owner: owner.to_string(),
            recipient: "*".to_string(),
            verb: "read".to_string(),
            resource_id: resource.to_string(),
        };
        let bounds = [grant("?agent", "GOL905")];
        let parent = if source == "concrete" {
            let raw::types::PersistentCard::Concrete(card) = raw::derive::derive_from_wallet(
                vec![grant("*/*/*/*/*", "GOL905")],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("concrete parent derivation failed") else {
                panic!("expected concrete parent");
            };
            card
        } else {
            raw::template().await
        };
        let parent_id = raw::id(&parent).await;
        let child = if source == "wallet" {
            raw::derive::derive_from_wallet(
                bounds.to_vec(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
        } else {
            raw::derive::derive(
                &parent,
                bounds.to_vec(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
        }
        .expect("template derivation failed");
        let raw::types::PersistentCard::Template(child) = child else {
            panic!("persistent slots must select a template");
        };
        let child_id = raw::id(&child).await;
        let inspected = raw::view(&child).await.unwrap();
        let child_parents = raw::parents(&child).await;
        let template = raw::template().await;
        let mut checks = vec![
            (
                "inspection preserves the slot before installation".to_string(),
                inspected.lower_positive.len() == 1
                    && inspected.lower_positive[0].owner == "?agent"
                    && inspected.lower_positive[0].recipient == "*"
                    && inspected.lower_positive[0].class == "env"
                    && inspected.lower_positive[0].verb == "read"
                    && inspected.lower_positive[0].resource_id == "GOL905",
            ),
            (
                "the template retains its parent".to_string(),
                child_parents == vec![parent_id.clone()],
            ),
            (
                "scope derivation rejects slots".to_string(),
                matches!(
                    raw::derive::derive_scope(
                        vec![&template],
                        bounds.to_vec(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new()
                    )
                    .await,
                    Err(raw::PermissionError::InvalidPattern(_))
                ),
            ),
        ];
        let broader = [grant("?agent", "GOL905_OTHER")];
        checks.push((
            "an overbroad universal envelope is refused".to_string(),
            matches!(
                raw::derive::derive(
                    &parent,
                    broader.to_vec(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    None
                )
                .await,
                Err(raw::PermissionError::LowerBoundTooBroad(_))
            ),
        ));
        let template = raw::template().await;
        checks.push((
            "a template parent is checked in the caller scope".to_string(),
            matches!(
                raw::derive::derive(
                    &template,
                    vec![grant("?agent", "GOL905_SCOPED")],
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    None
                )
                .await,
                Err(raw::PermissionError::LowerBoundTooBroad(_))
            ),
        ));
        raw::install(child, target_agent_id)
            .await
            .expect("template installation failed");
        (parent_id, child_id, checks)
    }

    async fn installed_template_grants(&self) -> Vec<(CardId, Vec<CardId>, String)> {
        let mut grants = Vec::new();
        for (kind, card) in raw::labelled_wallet().await {
            if kind != "concrete" {
                continue;
            }
            let Some(grant) = raw::view(&card)
                .await
                .unwrap()
                .lower_positive
                .into_iter()
                .find(|grant| grant.class == "env" && grant.resource_id == "GOL905")
            else {
                continue;
            };
            grants.push((raw::id(&card).await, raw::parents(&card).await, grant.owner));
        }
        grants.sort_by_key(|(id, _, _)| id.uuid);
        grants
    }

    async fn lend_scope_to_shared(&self, target: String, witness: String, release: PromiseId) {
        let scope_card = derive_scope_card().await;
        SharedScopeAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .hold_lent_scope(witness, release)
            .await
    }

    async fn lend_env_scope_to_waker(
        &self,
        target: String,
        witness: String,
        env_owner: String,
    ) -> (HandleChecks, HandleChecks) {
        let parent = parent_card().await;
        let scope_card = derive_env_scope_card(&parent, &env_owner).await;
        let root_card_id = raw::id(&raw::template().await).await;
        SharedScopeAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .wake_scope_user(witness, root_card_id)
            .await
    }

    async fn typed_card_scenario(
        &self,
        caller_agent_id: AgentId,
        target_agent_id: AgentId,
        target_name: String,
        mismatched_recipient: String,
    ) -> Vec<(String, bool)> {
        let mut checks = Vec::new();
        let mut check = |name: &str, passed: bool| checks.push((name.to_string(), passed));
        let template = parent_card().await;
        let grant = retained_inspect_grant(&template).await;
        let target = ScopeCardAgentClient::upsert(target_name).await;

        let card = permissions::derive_from_wallet(&lower_positive(grant.clone()), None)
            .await
            .expect("wallet derivation failed");
        let card_id = card.id().await;
        let view = card.inspect().await.expect("inspection failed");
        check(
            "inspect returns the requested grants",
            view.lower_positive == vec![grant.clone()]
                && view.lower_negative.is_empty()
                && view.upper_positive.is_empty()
                && view.upper_negative.is_empty(),
        );
        check(
            "a card without lifespan has no expiry",
            card.expires_at().await.is_none(),
        );
        check(
            "a wallet-derived card names its wallet parent",
            card.parents().await == vec![template.id().await],
        );

        let lifespan = Lifespan::try_from(Duration::from_secs(3600)).unwrap();
        let child = card
            .derive(&lower_positive(grant.clone()), Some(&lifespan))
            .await
            .expect("child derivation failed");
        check(
            "a child with lifespan has an expiry",
            child.expires_at().await.is_some(),
        );
        check(
            "a child names its parent",
            child.parents().await == vec![card_id.clone()],
        );
        let template_child = template.derive(&lower_positive(grant.clone()), None).await;
        let template_child_resolved = match &template_child {
            Ok(child) => {
                child.parents().await == vec![template.id().await]
                    && child
                        .inspect()
                        .await
                        .is_ok_and(|view| view.lower_positive == vec![grant.clone()])
            }
            Err(_) => false,
        };
        check(
            "the wallet's template card derives a resolved child",
            template_child_resolved,
        );

        let scope =
            permissions::derive_scope(&[(&template).into()], &lower_positive(grant.clone()))
                .await
                .expect("scope derivation failed");
        let (present, inspect_matches, scope_id) = target
            .with_scope_card(&scope)
            .inspect_lent_scope(raw::id(&raw::template().await).await)
            .await;
        check(
            "the callee observes the per-call scope card",
            present && inspect_matches,
        );
        check(
            "the scope card ends with the invocation",
            match scope_id {
                Some(scope_id) => !target.has_card(scope_id).await,
                None => false,
            },
        );

        let target_cards = target.wallet_card_count().await;
        child
            .install(&agent_holder(target_agent_id.clone()))
            .await
            .expect("install failed");
        check(
            "the target holds the installed card",
            target.wallet_card_count().await == target_cards + 1,
        );
        card.install(&agent_holder(caller_agent_id))
            .await
            .expect("self install failed");
        let Some(WalletCard::Concrete(installed)) = wallet_card(&card_id).await else {
            panic!("the installed card is missing from the wallet or is not concrete");
        };
        let revoked = installed.revoke().await;
        check("revoke cuts the card and its child", revoked == Ok(2));
        check(
            "the target loses the revoked child",
            target.wallet_card_count().await == target_cards,
        );
        check(
            "the caller loses the revoked card",
            wallet_card(&card_id).await.is_none(),
        );

        let broader = PatternGrant {
            verb: "install".to_string(),
            ..grant.clone()
        };
        check(
            "a lower bound beyond the wallet is too broad",
            matches!(
                permissions::derive_from_wallet(&lower_positive(broader), None).await,
                Err(PermissionError::LowerBoundTooBroad(_))
            ),
        );
        let mismatched = permissions::derive_from_wallet(
            &lower_positive(PatternGrant {
                recipient: mismatched_recipient,
                ..grant
            }),
            None,
        )
        .await
        .expect("mismatched-recipient derivation failed");
        let mismatch = mismatched.install(&agent_holder(target_agent_id)).await;
        check(
            "installing on a non-recipient agent is a recipient mismatch",
            matches!(mismatch, Err(PermissionError::InstallRecipientMismatch(_))),
        );

        checks
    }

    async fn keep_scope_card(&self, target: String) -> bool {
        let scope_card = derive_scope_card().await;
        let root_card_id = raw::id(&raw::template().await).await;
        let target_id = ScopeCardAgentClient::upsert(target)
            .await
            .agent_id()
            .await
            .expect("failed to get the scope-card agent ID");
        let mut client = ScopeCardInspectorClient::get_by_id(&target_id)
            .await
            .expect("failed to bind the scope-card inspector");
        client.set_default_scope_card(&scope_card);
        let observed = client
            .inspect_lent_scope(root_card_id.clone())
            .await
            .map(|invocation| invocation.value);
        let kept = KeptScopeCard {
            raw_scope_card: raw::derive_scope_card().await,
            root_card_id,
            id: scope_card.id().await,
            parents: scope_card.parents().await,
            expires_at: scope_card.expires_at().await,
            scope_card,
            client,
        };
        *self.kept_scope_card.borrow_mut() = Some(kept);
        matches!(observed, Ok((true, true, Some(_))))
    }

    async fn stale_scope_card_observations(&self, target: String) -> Vec<(String, bool)> {
        let KeptScopeCard {
            scope_card,
            client,
            raw_scope_card,
            root_card_id,
            id,
            parents,
            expires_at,
        } = self
            .kept_scope_card
            .borrow_mut()
            .take()
            .expect("no scope card was kept");
        let mut checks = Vec::new();
        checks.push(("id is unchanged".to_string(), scope_card.id().await == id));
        checks.push((
            "parents are unchanged".to_string(),
            scope_card.parents().await == parents,
        ));
        checks.push((
            "expiry is unchanged".to_string(),
            scope_card.expires_at().await == expires_at,
        ));
        checks.push((
            "inspect still works".to_string(),
            scope_card.inspect().await.is_ok(),
        ));
        checks.push((
            "the stale default scope card is denied".to_string(),
            matches!(
                client.inspect_lent_scope(root_card_id.clone()).await,
                Err(GolemReflectError::Denied(_))
            ),
        ));
        checks.push((
            "a stale per-call scope card is denied".to_string(),
            matches!(
                client
                    .with_scope_card(&scope_card)
                    .inspect_lent_scope(root_card_id.clone())
                    .await,
                Err(GolemReflectError::Denied(_))
            ),
        ));
        let raw_scope_card_id = raw::id(&raw_scope_card).await;
        checks.push((
            "a stale scope card on a raw synchronous call is denied".to_string(),
            matches!(
                scope_card_rpc(target)
                    .await
                    .invoke_and_await(
                        "inspect_scope".to_string(),
                        encode_parameters(vec![
                            raw_scope_card_id.to_value(),
                            root_card_id.to_value()
                        ]),
                        Some(&raw_scope_card),
                    )
                    .await,
                Err(RpcError::Denied(_))
            ),
        ));
        checks.push((
            "a stale scope card is not permitted as a scope parent".to_string(),
            matches!(
                permissions::derive_scope(&[(&scope_card).into()], &Bounds::default()).await,
                Err(PermissionError::NotPermitted(_))
            ),
        ));
        drop(client);
        drop(scope_card);
        drop(raw_scope_card);
        checks.push((
            "dropping the stale scope card does not trap".to_string(),
            true,
        ));
        checks
    }

    async fn lend_env_scope(
        &self,
        target: String,
        sealed: bool,
        env_owner: String,
    ) -> (Option<CardId>, Option<String>, bool, CardId) {
        let parent = parent_card().await;
        let template_grant = lent_env_grant(&parent).await;
        let slot_grant_is_invalid = matches!(
            permissions::derive_scope(&[(&parent).into()], &lower_positive(template_grant)).await,
            Err(PermissionError::InvalidPattern(_))
        );
        let scope_card = derive_env_scope_card(&parent, &env_owner).await;
        let root_card_id = raw::id(&raw::template().await).await;
        let (listed, value) = if sealed {
            SealedScopeAgentClient::upsert(target)
                .await
                .with_scope_card(&scope_card)
                .lent_scope_observation(root_card_id.clone())
                .await
        } else {
            ScopeCardAgentClient::upsert(target)
                .await
                .with_scope_card(&scope_card)
                .lent_scope_observation(root_card_id.clone())
                .await
        };
        (listed, value, slot_grant_is_invalid, root_card_id)
    }

    async fn lent_scope_observation(
        &self,
        root_card_id: CardId,
    ) -> (Option<CardId>, Option<String>) {
        lent_scope_observation(&root_card_id).await
    }

    async fn lend_scope_to_observer(&self, target: String) -> (bool, bool) {
        let scope_card = derive_scope_card().await;
        let root_card_id = raw::id(&raw::template().await).await;
        SealedScopeAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .observe_lent_scope(root_card_id)
            .await
    }

    async fn lend_scope_to_shared_observer(&self, target: String) -> (bool, bool) {
        let scope_card = derive_scope_card().await;
        let root_card_id = raw::id(&raw::template().await).await;
        SharedScopeAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .observe_lent_scope(root_card_id)
            .await
    }

    async fn labelled_wallet(&self) -> LabelledWallet {
        labelled_wallet().await
    }

    async fn lend_scope_to_wallet_lister(&self, target: String) -> LabelledWallet {
        let scope_card = derive_scope_card().await;
        ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .labelled_wallet()
            .await
    }

    async fn lend_scope_around_return(&self, target: String) -> Option<CardId> {
        let scope_card = derive_scope_card().await;
        let root_card_id = raw::id(&raw::template().await).await;
        ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .observe_lent_scope_around_return(root_card_id)
            .await
    }

    async fn observe_lent_scope_around_return(&self, root_card_id: CardId) -> Option<CardId> {
        let returned = ReturnGate::default();
        let after_return = self.lent_scope_after_return.clone();
        let background_root = root_card_id.clone();
        let background_returned = returned.clone();
        spawn_local(async move {
            background_returned.opened().await;
            let listed = lent_scope_card_observation(&background_root).await.2;
            after_return.borrow_mut().push(listed);
        });
        let listed = lent_scope_card_observation(&root_card_id).await.2;
        returned.open();
        listed
    }

    async fn upsert_before_return(
        &self,
        witness: String,
        begin: PromiseId,
        discard: PromiseId,
    ) -> Option<Result<(), String>> {
        use futures_concurrency::future::Race;
        println!("waiting to begin scoped upsert");
        await_promise(&begin).await;
        let upsert = async {
            Some(
                WasmRpc::upsert(
                    "GolemHostApi".to_string(),
                    encode_parameters(vec![SchemaValue::String(witness)]),
                )
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:?}")),
            )
        };
        let discard = async {
            await_promise(&discard).await;
            None
        };
        (upsert, discard).race().await
    }

    fn lent_scope_observations_after_return(&self) -> Vec<Option<CardId>> {
        self.lent_scope_after_return.borrow().clone()
    }

    async fn lend_scope_for_handle_use(
        &self,
        target: String,
        witness: String,
    ) -> Vec<(String, bool)> {
        let scope_card = derive_scope_card().await;
        ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .use_lent_scope_handles_around_return(witness)
            .await
    }

    async fn use_lent_scope_handles_around_return(&self, witness: String) -> Vec<(String, bool)> {
        let lent = raw::labelled_wallet()
            .await
            .into_iter()
            .find_map(|(kind, card)| (kind == "scope").then_some(card))
            .expect("the lent scope card is not listed");
        let derived = raw::derive_scope(&[&lent]).await;
        let lent_lendable = lend_to_witness(&witness, &lent).await.is_ok();
        let derived_lendable = match &derived {
            Ok(derived) => lend_to_witness(&witness, derived).await.is_ok(),
            Err(_) => false,
        };
        let before = vec![
            (
                "lending the lent card is permitted".to_string(),
                lent_lendable,
            ),
            (
                "deriving from the lent card is permitted".to_string(),
                derived.is_ok(),
            ),
            (
                "lending a card derived from the lent card is permitted".to_string(),
                derived_lendable,
            ),
        ];
        let derived = derived.expect("deriving from the lent scope card failed");
        let returned = ReturnGate::default();
        let background_returned = returned.clone();
        let after_return = self.lent_handle_checks_after_return.clone();
        spawn_local(async move {
            background_returned.opened().await;
            let own = raw::derive_scope_card().await;
            let lent_denied = matches!(
                lend_to_witness(&witness, &lent).await,
                Err(RpcError::Denied(_))
            );
            let derive_refused = matches!(
                raw::derive_scope(&[&lent]).await,
                Err(raw::PermissionError::NotPermitted(_))
            );
            let derived_denied = matches!(
                lend_to_witness(&witness, &derived).await,
                Err(RpcError::Denied(_))
            );
            let own_lendable = lend_to_witness(&witness, &own).await.is_ok();
            let checks = vec![
                ("lending the lent card is denied".to_string(), lent_denied),
                (
                    "deriving from the lent card is not permitted".to_string(),
                    derive_refused,
                ),
                (
                    "lending a card derived from the lent card is denied".to_string(),
                    derived_denied,
                ),
                (
                    "lending a card derived from the own wallet is permitted".to_string(),
                    own_lendable,
                ),
            ];
            after_return.borrow_mut().push(checks);
        });
        returned.open();
        before
    }

    fn lent_scope_handle_checks_after_return(&self) -> Vec<Vec<(String, bool)>> {
        self.lent_handle_checks_after_return.borrow().clone()
    }

    async fn lend_scope_held_through_drain(
        &self,
        target: String,
        witness: String,
        witness_release: PromiseId,
        root_expiry: Expiry,
    ) -> PromiseId {
        let template = parent_card().await;
        let grant = retained_inspect_grant(&template).await;
        let mut expiring = None;
        for card in permissions::wallet().await {
            if let WalletCard::Concrete(card) = card
                && card.expires_at().await.map(expiry) == Some(root_expiry)
            {
                expiring = Some(card);
                break;
            }
        }
        let expiring =
            expiring.expect("no concrete wallet card expires at the requested root expiry");
        let scope_card = permissions::derive_scope(
            &[(&expiring).into(), (&template).into()],
            &lower_positive(grant),
        )
        .await
        .expect("scope-card derivation failed");
        ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .hold_lent_scope_through_drain(witness, witness_release)
            .await
    }

    async fn hold_lent_scope_through_drain(
        &self,
        witness: String,
        witness_release: PromiseId,
    ) -> PromiseId {
        let template = raw::template().await;
        let release = create_promise().await;
        let background_release = release.clone();
        let returned = ReturnGate::default();
        let background_returned = returned.clone();
        let after_return = self.lent_scope_after_return.clone();
        spawn_local(async move {
            background_returned.opened().await;
            await_promise(&background_release).await;
            let root_card_id = raw::id(&template).await;
            let listed = lent_scope_card_observation(&root_card_id).await.2;
            after_return.borrow_mut().push(listed);
            scope_card_rpc(witness)
                .await
                .invoke_and_await(
                    "await_release".to_string(),
                    encode_parameters(vec![witness_release.to_value()]),
                    None,
                )
                .await
                .expect("waiting for the witness release failed");
            raw::view(&template)
                .await
                .expect("inspecting the initial card failed");
        });
        returned.open();
        release
    }

    async fn expiring_scope_expiries(
        &self,
        target: String,
        parent_expiries: Vec<Expiry>,
    ) -> (Option<Expiry>, Option<Expiry>, (bool, Option<Expiry>)) {
        let template = parent_card().await;
        let grant = retained_inspect_grant(&template).await;
        let mut concrete = permissions::wallet()
            .await
            .into_iter()
            .filter_map(|card| match card {
                WalletCard::Concrete(card) => Some(card),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut expiring = Vec::new();
        for wanted in &parent_expiries {
            let mut position = None;
            for (index, card) in concrete.iter().enumerate() {
                if card.expires_at().await.map(expiry) == Some(*wanted) {
                    position = Some(index);
                    break;
                }
            }
            let position =
                position.expect("no concrete wallet card expires at a requested parent expiry");
            expiring.push(concrete.swap_remove(position));
        }
        let earliest = parent_expiries.iter().copied().min();
        let mut parents = expiring.iter().map(Into::into).collect::<Vec<_>>();
        parents.push((&template).into());
        let scope_card = permissions::derive_scope(&parents, &lower_positive(grant))
            .await
            .expect("scope-card derivation failed");
        let lent = ScopeCardAgentClient::upsert(target)
            .await
            .with_scope_card(&scope_card)
            .lent_scope_expiry()
            .await;
        (earliest, scope_card.expires_at().await.map(expiry), lent)
    }

    async fn lent_scope_expiry(&self) -> (bool, Option<Expiry>) {
        let scope_card = permissions::wallet()
            .await
            .into_iter()
            .find_map(|card| match card {
                WalletCard::Scope(card) => Some(card),
                _ => None,
            });
        match scope_card {
            Some(scope_card) => (true, scope_card.expires_at().await.map(expiry)),
            None => (false, None),
        }
    }

    async fn keep_derived_cards(&self, child_lifespan: Option<String>) -> (CardId, CardId) {
        let parent = raw::derive_from_wallet().await;
        let child = raw::derive_child_with_lifespan(&parent, child_lifespan).await;
        let ids = (raw::id(&parent).await, raw::id(&child).await);
        *self.kept_cards.borrow_mut() = KeptCards {
            parent: Some(parent),
            child: Some(Rc::new(child)),
        };
        ids
    }

    async fn revoke_kept_parent(&self) -> u32 {
        let parent = self
            .kept_cards
            .borrow_mut()
            .parent
            .take()
            .expect("no kept parent card");
        raw::revoke(parent)
            .await
            .expect("failed to revoke the kept parent card")
    }

    async fn use_kept_child(&self) -> Vec<String> {
        let child = self.kept_child();
        vec![
            raw::outcome(&raw::view(&child).await),
            raw::outcome(&raw::try_derive_empty_child(&child).await),
        ]
    }

    async fn derive_from_kept_child(&self, lifespan: Option<String>) -> String {
        let child = self.kept_child();
        raw::outcome(&raw::try_derive_empty_child_with_lifespan(&child, lifespan).await)
    }

    async fn derive_from_wallet_card(&self, card_id: CardId) -> String {
        let parent = raw::wallet_card(&card_id)
            .await
            .expect("the parent card is not in the wallet");
        raw::outcome(&raw::try_derive_empty_child(&parent).await)
    }

    async fn install_kept_child(&self, target_agent_id: AgentId) -> String {
        let child = self
            .kept_cards
            .borrow_mut()
            .child
            .take()
            .expect("no kept child card");
        let child = Rc::into_inner(child).expect("the kept child card is still borrowed");
        raw::outcome(&raw::install(child, target_agent_id).await)
    }

    async fn kept_child_id(&self) -> CardId {
        raw::id(&self.kept_child()).await
    }

    async fn send_derived_card(&self, target: String) -> Vec<String> {
        let card = derive_persistent_card_from_wallet().await;
        ScopeCardAgentClient::upsert(target)
            .await
            .use_received_card(card)
            .await
    }

    async fn use_received_card(&self, card: PermissionCard) -> Vec<String> {
        vec![
            typed_outcome(&card.inspect().await),
            typed_outcome(&card.derive(&Bounds::default(), None).await),
        ]
    }

    async fn use_moved_card(&self) -> String {
        let card = derive_persistent_card_from_wallet().await;
        // Decoding takes the handle out of `card`, as sending it to another agent does.
        let _decoded = PermissionCard::from_value(&card.to_value()).expect("card decodes");
        format!("{:?}", card.id().await)
    }
}

/// The environment variable that `ScopeCardAgent::lend_env_scope` lends the
/// read of through a scope card.
const LENT_ENV: &str = "LENT_ENV";
/// Visible only to an agent whose own wallet grants its read.
const OWN_ENV: &str = "OWN_ENV";
const SCOPE_USER_CHECKED: &str = "scope user checked";

/// Reads the environment through the host on every call; the std
/// environment is read once and cached by the guest.
fn host_environment(name: &str) -> Option<String> {
    golem_rust::wasip3::cli::environment::get_environment()
        .into_iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value)
}

/// The grant of the read of [`LENT_ENV`] on `parent`.
async fn lent_env_grant(parent: &PolymorphicPermissionCard) -> PatternGrant {
    parent
        .inspect()
        .await
        .expect("failed to inspect parent card")
        .lower_positive
        .into_iter()
        .find(|grant| grant.class == "env" && grant.resource_id == LENT_ENV)
        .expect("parent card does not grant the lent environment variable")
}

/// Derives a scope card from `parent` that grants only the read of [`LENT_ENV`] by the agents of
/// the environment `env_owner`.
async fn derive_env_scope_card(parent: &PolymorphicPermissionCard, env_owner: &str) -> ScopeCard {
    let grant = PatternGrant {
        owner: format!("{env_owner}/*/*"),
        ..lent_env_grant(parent).await
    };
    permissions::derive_scope(&[parent.into()], &lower_positive(grant))
        .await
        .expect("scope-card derivation failed")
}

async fn lent_scope_observation(root_card_id: &CardId) -> (Option<CardId>, Option<String>) {
    let listed = match raw::children_of(root_card_id).await.first() {
        Some(card) => Some(raw::id(card).await),
        None => None,
    };
    (listed, host_environment(LENT_ENV))
}

/// A scope-card callee whose provisioning decides whether it may inspect
/// cards.
#[agent_definition(serial = true)]
pub trait SealedScopeAgent {
    fn new(name: String) -> Self;

    /// The id of a scope card lent by an agent whose initial card is
    /// `root_card_id`, if the wallet lists it, and the value of [`LENT_ENV`]
    /// visible to this agent.
    async fn lent_scope_observation(
        &self,
        root_card_id: CardId,
    ) -> (Option<CardId>, Option<String>);

    /// Whether the wallet lists a scope card lent by an agent whose initial
    /// card is `root_card_id`, and whether every such handle is refused as a
    /// `derive-scope` parent.
    async fn observe_lent_scope(&self, root_card_id: CardId) -> (bool, bool);
}

pub struct SealedScopeAgentImpl {
    _name: String,
}

#[agent_implementation]
impl SealedScopeAgent for SealedScopeAgentImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn lent_scope_observation(
        &self,
        root_card_id: CardId,
    ) -> (Option<CardId>, Option<String>) {
        lent_scope_observation(&root_card_id).await
    }

    async fn observe_lent_scope(&self, root_card_id: CardId) -> (bool, bool) {
        observe_lent_scope(&root_card_id).await
    }
}

/// Whether the wallet lists a scope card lent by an agent whose initial card is `root_card_id`,
/// and whether every such handle is refused as a `derive-scope` parent.
async fn observe_lent_scope(root_card_id: &CardId) -> (bool, bool) {
    let listed = raw::children_of(root_card_id).await;
    let mut parent_refused = true;
    for card in &listed {
        if !matches!(
            raw::derive_scope(&[card]).await,
            Err(raw::PermissionError::NotPermitted(_))
        ) {
            parent_refused = false;
            break;
        }
    }
    (!listed.is_empty(), parent_refused)
}

/// An agent with `serial = false` that keeps the handle of a scope card lent to one invocation in
/// its shared agent value, so that its other invocations can try to use it.
#[agent_definition(serial = false)]
pub trait SharedScopeAgent {
    fn new(name: String) -> Self;

    /// Creates the promise that `hold_lent_scope` waits for.
    async fn create_release(&self) -> PromiseId;

    /// Keeps the handle of the scope card lent to this invocation in the agent value, then uses
    /// it towards the `ScopeCardAgent` `witness`: before an await, after waiting for `release`,
    /// in background work that runs before the return, and in background work that runs only
    /// after the return. Keeps the named checks in the agent value.
    async fn hold_lent_scope(&self, witness: String, release: PromiseId);

    /// Whether the agent value holds a lent scope-card handle.
    fn holds_lent_scope(&self) -> bool;

    /// Whether the wallet lists a scope card lent by an agent whose initial
    /// card is `root_card_id`, and whether every such handle is refused as a
    /// `derive-scope` parent.
    async fn observe_lent_scope(&self, root_card_id: CardId) -> (bool, bool);

    /// Uses the kept handle towards `witness`, and as a derivation parent, from this invocation.
    /// Keeps the named checks in the agent value and returns them.
    async fn use_held_scope(&self, witness: String) -> Vec<(String, bool)>;

    /// The checks of `hold_lent_scope` and of its background work before the return, in the
    /// order they ran, the checks of each `use_held_scope`, and the checks of the background
    /// work that ran after the return.
    fn scope_checks(&self) -> (HandleChecks, Vec<HandleChecks>, HandleChecks);

    /// Spawns a task and returns at once. The task waits on a local channel that only
    /// `wake_scope_user` completes, so this invocation settles. Once woken, the task tries to
    /// use the scope card lent to the invocation that woke it: it looks for the card, which an
    /// agent with the initial card `root_card_id` lent, in its wallet, reads [`LENT_ENV`], and
    /// uses the kept handle towards the `ScopeCardAgent` `witness` and as a derivation parent. It
    /// also reads [`OWN_ENV`]. It makes the same checks again after each of `releases`, and prints
    /// [`SCOPE_USER_CHECKED`] after each round.
    async fn leave_scope_user(&self, witness: String, releases: Vec<PromiseId>);

    /// Keeps the handle of the scope card lent to this invocation in the agent value, wakes the
    /// task of `leave_scope_user` and waits until it ran. Returns the named checks of this
    /// invocation's own use of the card, which it makes after the task ran, and those of the
    /// task.
    async fn wake_scope_user(
        &self,
        witness: String,
        root_card_id: CardId,
    ) -> (Vec<(String, bool)>, Vec<(String, bool)>);

    /// The checks of the task of `leave_scope_user`, by round.
    fn scope_user_checks(&self) -> Vec<Vec<(String, bool)>>;

    /// Spawns a task and returns at once. The task waits on a local channel that only
    /// `wake_card_deriver` completes, so this invocation settles. Once woken, the task derives a
    /// concrete card from this agent's initial card, and derives a template card from it and
    /// installs that in the agent `target_agent_id`.
    async fn leave_card_deriver(&self, target_agent_id: AgentId);

    /// Wakes the task of `leave_card_deriver`, waits until it ran, and derives a concrete card
    /// itself. Returns the concrete cards that the task and this invocation derived.
    async fn wake_card_deriver(&self) -> (CardId, CardId);

    /// The concrete card that the task of `leave_card_deriver` derived.
    fn late_derived_card(&self) -> Option<CardId>;

    /// Spawns a task and returns at once. The task waits on a local channel that only
    /// `wake_scope_lender` completes, so this invocation settles. Once woken, the task derives a
    /// scope card from this agent's initial card and tries to lend it to the `ScopeCardAgent`
    /// `witness`.
    async fn leave_scope_lender(&self, witness: String);

    /// Wakes the task of `leave_scope_lender`, waits until it ran, and does the same itself.
    /// Returns whether the lend of the task and that of this invocation were permitted.
    async fn wake_scope_lender(&self, witness: String) -> (bool, bool);

    /// Whether the lend of the task of `leave_scope_lender` was permitted.
    fn late_lend_permitted(&self) -> Option<bool>;
}

pub struct SharedScopeAgentImpl {
    held: Rc<RefCell<Option<Rc<raw::Card>>>>,
    holder_checks: Rc<RefCell<HandleChecks>>,
    other_checks: RefCell<Vec<HandleChecks>>,
    after_return_checks: Rc<RefCell<HandleChecks>>,
    /// Wakes the task of `leave_scope_user` with the initial card of the lender.
    wake_scope_user: RefCell<Option<futures::channel::oneshot::Sender<CardId>>>,
    scope_user_checks: Rc<RefCell<Vec<HandleChecks>>>,
    scope_user_done: ReturnGate,
    /// Wakes the task of `leave_card_deriver` or of `leave_scope_lender`.
    wake_card_work: RefCell<Option<futures::channel::oneshot::Sender<()>>>,
    card_work_done: ReturnGate,
    late_derived_card: Rc<RefCell<Option<CardId>>>,
    late_lend_permitted: Rc<Cell<Option<bool>>>,
}

impl SharedScopeAgentImpl {
    /// The channel that `run_card_work` completes.
    fn card_work_woken(&self) -> futures::channel::oneshot::Receiver<()> {
        let (wake, woken) = futures::channel::oneshot::channel();
        *self.wake_card_work.borrow_mut() = Some(wake);
        woken
    }

    /// Wakes the task that waits on `card_work_woken`, and waits until it ran.
    async fn run_card_work(&self) {
        self.wake_card_work
            .borrow_mut()
            .take()
            .expect("no task waits")
            .send(())
            .expect("the task waits");
        self.card_work_done.opened().await;
    }
}

/// Whether a scope card that the running code derives from the agent's initial card can be lent to
/// `witness`.
async fn own_scope_card_is_lendable(witness: &str) -> bool {
    let own = raw::derive_scope_card().await;
    lend_to_witness(witness, &own).await.is_ok()
}

/// Whether lending `card` to `witness` and deriving from `card` are both refused.
async fn handle_refused(witness: &str, card: &raw::Card) -> HandleChecks {
    vec![
        (
            "lending the held card is denied".to_string(),
            matches!(
                lend_to_witness(witness, card).await,
                Err(RpcError::Denied(_))
            ),
        ),
        (
            "deriving from the held card is not permitted".to_string(),
            matches!(
                raw::derive_scope(&[card]).await,
                Err(raw::PermissionError::NotPermitted(_))
            ),
        ),
    ]
}

#[agent_implementation]
impl SharedScopeAgent for SharedScopeAgentImpl {
    fn new(_name: String) -> Self {
        Self {
            held: Rc::default(),
            holder_checks: Rc::default(),
            other_checks: RefCell::default(),
            after_return_checks: Rc::default(),
            wake_scope_user: RefCell::default(),
            scope_user_checks: Rc::default(),
            scope_user_done: ReturnGate::default(),
            wake_card_work: RefCell::default(),
            card_work_done: ReturnGate::default(),
            late_derived_card: Rc::default(),
            late_lend_permitted: Rc::default(),
        }
    }

    async fn create_release(&self) -> PromiseId {
        create_promise().await
    }

    async fn hold_lent_scope(&self, witness: String, release: PromiseId) {
        let lent = Rc::new(
            raw::labelled_wallet()
                .await
                .into_iter()
                .find_map(|(kind, card)| (kind == "scope").then_some(card))
                .expect("the lent scope card is not listed"),
        );
        *self.held.borrow_mut() = Some(lent.clone());
        let checks = self.holder_checks.clone();
        let record = move |check: &str, holds: bool| {
            checks.borrow_mut().push((check.to_string(), holds));
        };
        record(
            "lending the lent card before an await is permitted",
            lend_to_witness(&witness, &lent).await.is_ok(),
        );
        await_promise(&release).await;
        record(
            "lending the lent card after an await is permitted",
            lend_to_witness(&witness, &lent).await.is_ok(),
        );

        let background_done = ReturnGate::default();
        spawn_local({
            let witness = witness.clone();
            let lent = lent.clone();
            let record = record.clone();
            let background_done = background_done.clone();
            async move {
                record(
                    "lending the lent card in background work before the return is permitted",
                    lend_to_witness(&witness, &lent).await.is_ok(),
                );
                background_done.open();
            }
        });
        background_done.opened().await;

        let returned = ReturnGate::default();
        spawn_local({
            let returned = returned.clone();
            let after_return = self.after_return_checks.clone();
            async move {
                returned.opened().await;
                let refused = handle_refused(&witness, &lent).await;
                after_return.borrow_mut().extend(refused);
            }
        });
        returned.open();
    }

    fn holds_lent_scope(&self) -> bool {
        self.held.borrow().is_some()
    }

    async fn observe_lent_scope(&self, root_card_id: CardId) -> (bool, bool) {
        observe_lent_scope(&root_card_id).await
    }

    async fn use_held_scope(&self, witness: String) -> HandleChecks {
        let held = self
            .held
            .borrow()
            .clone()
            .expect("no lent scope-card handle is held");
        let checks = handle_refused(&witness, &held).await;
        self.other_checks.borrow_mut().push(checks.clone());
        checks
    }

    fn scope_checks(&self) -> (HandleChecks, Vec<HandleChecks>, HandleChecks) {
        (
            self.holder_checks.borrow().clone(),
            self.other_checks.borrow().clone(),
            self.after_return_checks.borrow().clone(),
        )
    }

    async fn leave_scope_user(&self, witness: String, releases: Vec<PromiseId>) {
        let (wake, woken) = futures::channel::oneshot::channel::<CardId>();
        *self.wake_scope_user.borrow_mut() = Some(wake);
        let held = self.held.clone();
        let kept_checks = self.scope_user_checks.clone();
        let done = self.scope_user_done.clone();
        spawn_local(async move {
            let Ok(root_card_id) = woken.await else {
                return;
            };
            let held = held
                .borrow()
                .clone()
                .expect("no lent scope-card handle is held");
            let round = async || {
                let (listed, value) = lent_scope_observation(&root_card_id).await;
                let mut checks = vec![
                    (
                        "the wallet lists no lent card".to_string(),
                        listed.is_none(),
                    ),
                    (
                        "the lent grant does not authorize".to_string(),
                        value.is_none(),
                    ),
                ];
                checks.extend(handle_refused(&witness, &held).await);
                checks.push((
                    "the agent's own grant authorizes".to_string(),
                    host_environment(OWN_ENV).is_some(),
                ));
                kept_checks.borrow_mut().push(checks);
                println!("{SCOPE_USER_CHECKED}");
            };
            round().await;
            done.open();
            for release in releases {
                await_promise(&release).await;
                round().await;
            }
        });
    }

    async fn wake_scope_user(
        &self,
        witness: String,
        root_card_id: CardId,
    ) -> (HandleChecks, HandleChecks) {
        let lent = Rc::new(
            raw::labelled_wallet()
                .await
                .into_iter()
                .find_map(|(kind, card)| (kind == "scope").then_some(card))
                .expect("the lent scope card is not listed"),
        );
        *self.held.borrow_mut() = Some(lent.clone());
        self.wake_scope_user
            .borrow_mut()
            .take()
            .expect("no task waits")
            .send(root_card_id.clone())
            .expect("the task waits");
        self.scope_user_done.opened().await;
        let (listed, value) = lent_scope_observation(&root_card_id).await;
        let own_checks = vec![
            (
                "the wallet lists the lent card".to_string(),
                listed.is_some(),
            ),
            ("the lent grant authorizes".to_string(), value.is_some()),
            (
                "lending the lent card is permitted".to_string(),
                lend_to_witness(&witness, &lent).await.is_ok(),
            ),
        ];
        let task_checks = self.scope_user_checks.borrow().last().cloned();
        (own_checks, task_checks.expect("the task ran"))
    }

    fn scope_user_checks(&self) -> Vec<HandleChecks> {
        self.scope_user_checks.borrow().clone()
    }

    async fn leave_card_deriver(&self, target_agent_id: AgentId) {
        let woken = self.card_work_woken();
        let derived_card = self.late_derived_card.clone();
        let done = self.card_work_done.clone();
        spawn_local(async move {
            if woken.await.is_err() {
                return;
            }
            let parent = raw::template().await;
            let concrete = raw::derive_child(&parent).await;
            let grant = raw::PatternGrant {
                class: "env".to_string(),
                owner: "?agent".to_string(),
                recipient: "*".to_string(),
                verb: "read".to_string(),
                resource_id: LENT_ENV.to_string(),
            };
            let template = raw::derive::derive(
                &parent,
                vec![grant],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
            .await
            .expect("template derivation failed");
            let raw::types::PersistentCard::Template(template) = template else {
                panic!("persistent slots must select a template");
            };
            raw::install(template, target_agent_id)
                .await
                .expect("template installation failed");
            *derived_card.borrow_mut() = Some(raw::id(&concrete).await);
            done.open();
        });
    }

    async fn wake_card_deriver(&self) -> (CardId, CardId) {
        self.run_card_work().await;
        let own = raw::derive_child(&raw::template().await).await;
        let late = self.late_derived_card().expect("the task derived a card");
        (late, raw::id(&own).await)
    }

    fn late_derived_card(&self) -> Option<CardId> {
        self.late_derived_card.borrow().clone()
    }

    async fn leave_scope_lender(&self, witness: String) {
        let woken = self.card_work_woken();
        let permitted = self.late_lend_permitted.clone();
        let done = self.card_work_done.clone();
        spawn_local(async move {
            if woken.await.is_err() {
                return;
            }
            permitted.set(Some(own_scope_card_is_lendable(&witness).await));
            done.open();
        });
    }

    async fn wake_scope_lender(&self, witness: String) -> (bool, bool) {
        self.run_card_work().await;
        let own = own_scope_card_is_lendable(&witness).await;
        let late = self.late_lend_permitted().expect("the task tried to lend");
        (late, own)
    }

    fn late_lend_permitted(&self) -> Option<bool> {
        self.late_lend_permitted.get()
    }
}

#[agent_definition(ephemeral, serial = true)]
pub trait EphemeralScopeCardAgent {
    fn new(name: String) -> Self;

    async fn revoke_card_by_id(&self, card_id: CardId) -> u32;
}

pub struct EphemeralScopeCardAgentImpl {
    _name: String,
}

#[agent_implementation]
impl EphemeralScopeCardAgent for EphemeralScopeCardAgentImpl {
    fn new(name: String) -> Self {
        Self { _name: name }
    }

    async fn revoke_card_by_id(&self, card_id: CardId) -> u32 {
        raw::revoke(
            raw::wallet_card(&card_id)
                .await
                .expect("card to revoke is not installed"),
        )
        .await
        .expect("card revocation failed")
    }
}

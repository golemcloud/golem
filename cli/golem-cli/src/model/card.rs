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

use crate::model::cli_output::StructuredOutput;
use crate::model::grant::format_grants;
use crate::model::masking::Masked;
use crate::model::text_format::*;
use golem_client::model::{CardManagedBy, ComponentDto, StoredCard};
use golem_common::model::Timestamp;
use golem_common::model::agent::AgentTypeName;
use golem_common::model::card::{PolymorphicCard, PolymorphicPermissionPattern};
use golem_common::model::component::{ComponentId, ComponentName, ComponentRevision};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardGetView(pub StoredCard);

impl Masked for CardGetView {}

impl MessageWithFields for CardGetView {
    fn message(&self) -> String {
        format!("Got card {}", format_message_highlight(card_id(&self.0)))
    }

    fn fields(&self) -> Vec<(String, String)> {
        card_fields(&self.0)
    }
}

impl StructuredOutput for CardGetView {
    const KIND: &'static str = "card.get";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardListView {
    pub cards: Vec<StoredCard>,
}

impl TextOutput for CardListView {
    fn log(&self) {
        let mut table = new_table_full_condensed(vec![
            Column::new("ID"),
            Column::new("Kind").fixed(),
            Column::new("Parents").fixed(),
            Column::new("System").fixed(),
            Column::new("Managed by"),
            Column::new("Expires at").fixed(),
            Column::new("Grants").fixed(),
        ]);

        for card in &self.cards {
            table.add_row(vec![
                card_id(card).to_string(),
                card_kind(card).to_string(),
                card_parent_count(card).to_string(),
                card_system(card).to_string(),
                card_managed_by(card),
                card_expires_at(card),
                card_grant_count(card).to_string(),
            ]);
        }

        log_table(table);
    }
}

impl StructuredOutput for CardListView {
    const KIND: &'static str = "card.list";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardRevokeView {
    pub revoked_card_ids: Vec<Uuid>,
}

impl TextOutput for CardRevokeView {
    fn log(&self) {
        logln(format!("Revoked {} card(s)", self.revoked_card_ids.len()));

        let mut table = new_table_full_condensed(vec![Column::new("Revoked card ID")]);

        for card_id in &self.revoked_card_ids {
            table.add_row(vec![card_id.to_string()]);
        }

        log_table(table);
    }
}

impl StructuredOutput for CardRevokeView {
    const KIND: &'static str = "card.revoke";
}

/// Says that a view shows declarations of component revisions, not cards that an actor holds.
pub const DECLARED_NOT_WALLET: &str = "These are initial cards that component revisions declared, not the current wallet of an actor.";

/// Says that the deployment view can leave out components: the server lists only the components
/// that the reader may view, and gives no sign of the others.
pub const ONLY_VIEWABLE_COMPONENTS: &str = "Only components that you may view are listed.";

/// Says that the view shows the initial card only.
pub const INITIAL_CARD_ONLY: &str = "Cards that the actor got after its creation, for example installed or derived cards, are not shown.";

/// The initial card that one component revision declared for one actor type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredInitialCard {
    pub agent_type: String,
    pub component_name: String,
    pub component_id: Uuid,
    pub component_revision: u64,
    pub lower_positive: Vec<String>,
    pub lower_negative: Vec<String>,
    pub upper_positive: Vec<String>,
    pub upper_negative: Vec<String>,
}

impl DeclaredInitialCard {
    /// The grants of `card`, the initial card that `component_revision` of a component declares
    /// for `agent_type`. The card ID is left out: the same ID can belong to several revisions.
    pub fn new(
        agent_type: &AgentTypeName,
        component_name: &ComponentName,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        card: &PolymorphicCard,
    ) -> anyhow::Result<Self> {
        let render = |grants: &[PolymorphicPermissionPattern]| {
            grants
                .iter()
                .map(|grant| grant.render().map_err(anyhow::Error::msg))
                .collect::<anyhow::Result<Vec<_>>>()
        };
        Ok(Self {
            agent_type: agent_type.0.clone(),
            component_name: component_name.0.clone(),
            component_id: component_id.0,
            component_revision: component_revision.get(),
            lower_positive: render(&card.lower_positive)?,
            lower_negative: render(&card.lower_negative)?,
            upper_positive: render(&card.upper_positive)?,
            upper_negative: render(&card.upper_negative)?,
        })
    }

    /// The initial card that `component` declares for `agent_type`, or `None` when it declares
    /// none for it.
    pub fn declared_by(
        component: &ComponentDto,
        agent_type: &AgentTypeName,
    ) -> anyhow::Result<Option<Self>> {
        component
            .metadata
            .agent_type_provision_configs
            .get(agent_type)
            .map(|config| {
                Self::new(
                    agent_type,
                    &component.component_name,
                    component.id,
                    component.revision,
                    &config.initial_permissions,
                )
            })
            .transpose()
    }

    /// Every initial card that `component` declares for an actor type, by actor type.
    pub fn all_declared_by(component: &ComponentDto) -> anyhow::Result<Vec<Self>> {
        component
            .metadata
            .agent_type_provision_configs
            .iter()
            .map(|(agent_type, config)| {
                Self::new(
                    agent_type,
                    &component.component_name,
                    component.id,
                    component.revision,
                    &config.initial_permissions,
                )
            })
            .collect()
    }
}

impl Masked for DeclaredInitialCard {}

impl MessageWithFields for DeclaredInitialCard {
    fn message(&self) -> String {
        format!("Actor type {}", format_message_highlight(&self.agent_type))
    }

    fn fields(&self) -> Vec<(String, String)> {
        let mut fields = FieldsBuilder::new();
        fields
            .field(
                "Component",
                &format!("{} ({})", self.component_name, self.component_id),
            )
            .field("Component revision", &self.component_revision);
        declared_grant_fields(&mut fields, self);
        fields.build()
    }
}

fn declared_grant_fields(fields: &mut FieldsBuilder, card: &DeclaredInitialCard) {
    fields
        .field("Lower positive", &format_grants(&card.lower_positive))
        .field("Lower negative", &format_grants(&card.lower_negative))
        .field("Upper positive", &format_grants(&card.upper_positive))
        .field("Upper negative", &format_grants(&card.upper_negative));
}

/// `golem card list --deployment`: the initial cards that the components of one deployment
/// declared, by actor type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentInitialCardsView {
    pub deployment_revision: u64,
    /// Always true: the server leaves out each component that the reader may not view.
    pub only_viewable_components: bool,
    pub note: String,
    pub cards: Vec<DeclaredInitialCard>,
}

impl DeploymentInitialCardsView {
    pub fn new(deployment_revision: u64, cards: Vec<DeclaredInitialCard>) -> Self {
        Self {
            deployment_revision,
            only_viewable_components: true,
            note: format!("{DECLARED_NOT_WALLET} {ONLY_VIEWABLE_COMPONENTS}"),
            cards,
        }
    }

    fn header_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "Initial cards that deployment {} declared, by actor type.",
                self.deployment_revision
            ),
            DECLARED_NOT_WALLET.to_string(),
            ONLY_VIEWABLE_COMPONENTS.to_string(),
        ];
        if self.cards.is_empty() {
            lines.push("No initial card to show.".to_string());
        }
        lines
    }
}

impl TextOutput for DeploymentInitialCardsView {
    fn log(&self) {
        for line in self.header_lines() {
            logln(line);
        }
        for card in &self.cards {
            logln("");
            card.log();
        }
    }
}

impl StructuredOutput for DeploymentInitialCardsView {
    const KIND: &'static str = "card.list.deployment";
}

/// A successful update of an actor to another component revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorRevisionUpdate {
    pub timestamp: Timestamp,
    pub target_revision: u64,
}

/// `golem card list --actor <actor> --at-creation`: the initial card that the component revision
/// declared which the actor was created with. For a fork, the revision that the original actor
/// was created with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInitialCardAtCreationView {
    pub agent_id: Uuid,
    pub forked: bool,
    pub current_revision: u64,
    pub successful_updates: Vec<ActorRevisionUpdate>,
    pub note: String,
    pub card: DeclaredInitialCard,
}

impl AgentInitialCardAtCreationView {
    pub fn new(
        agent_id: Uuid,
        forked: bool,
        current_revision: u64,
        successful_updates: Vec<ActorRevisionUpdate>,
        card: DeclaredInitialCard,
    ) -> Self {
        let note = creation_note(forked, card.component_revision, current_revision);
        Self {
            agent_id,
            forked,
            current_revision,
            successful_updates,
            note,
            card,
        }
    }
}

/// The sentences that say what the creation view shows. A fork copies the first oplog entry of
/// the actor that it was forked from, so its creation revision is the one of the original actor.
fn creation_note(forked: bool, creation_revision: u64, current_revision: u64) -> String {
    let mut sentences = Vec::new();
    if forked {
        sentences.push(format!(
            "This actor is a fork: its first oplog entry is a copy, so revision {creation_revision} is the revision that the original actor was created with, and this card is not one that the fork started with."
        ));
    } else {
        sentences.push(format!(
            "This is the initial card that revision {creation_revision} declared, and the actor was created with this revision."
        ));
    }
    sentences.push("It is not the current wallet of the actor.".to_string());
    if current_revision != creation_revision {
        sentences.push(format!("The actor runs revision {current_revision} now."));
    }
    sentences.push(INITIAL_CARD_ONLY.to_string());
    sentences.join(" ")
}

impl Masked for AgentInitialCardAtCreationView {}

impl MessageWithFields for AgentInitialCardAtCreationView {
    fn message(&self) -> String {
        format!(
            "Initial card at the creation of actor {}\n{}",
            format_message_highlight(&self.agent_id),
            self.note
        )
    }

    fn fields(&self) -> Vec<(String, String)> {
        let mut fields = FieldsBuilder::new();
        fields
            .field("Actor ID", &self.agent_id)
            .field("Actor type", &self.card.agent_type)
            .field(
                "Component",
                &format!("{} ({})", self.card.component_name, self.card.component_id),
            )
            .field(
                if self.forked {
                    "Original actor created with revision"
                } else {
                    "Created with revision"
                },
                &self.card.component_revision,
            )
            .fmt_field_optional(
                "Current revision",
                &self.current_revision,
                self.current_revision != self.card.component_revision,
                |revision| format!("{revision} (the actor runs this revision now)"),
            )
            .fmt_field_optional("Fork", &self.forked, self.forked, |_| {
                "yes: the revision above is the one of the original actor".to_string()
            })
            .fmt_field_optional(
                "Successful updates",
                &self.successful_updates,
                !self.successful_updates.is_empty(),
                |updates| {
                    updates
                        .iter()
                        .map(|update| {
                            format!(
                                "{} to revision {}",
                                update.timestamp, update.target_revision
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                },
            );
        declared_grant_fields(&mut fields, &self.card);
        fields.build()
    }
}

impl StructuredOutput for AgentInitialCardAtCreationView {
    const KIND: &'static str = "card.list.at-creation";
}

fn card_fields(card: &StoredCard) -> Vec<(String, String)> {
    let mut fields = FieldsBuilder::new();

    fields
        .fmt_field("Card ID", &card_id(card), format_main_id)
        .field("Kind", &card_kind(card))
        .field("Parent IDs", &format_ids(card_parent_ids(card)))
        .field("System", &card_system(card))
        .field("Managed by", &card_managed_by(card))
        .field("Created at", &card_created_at(card))
        .field("Expires at", &card_expires_at(card))
        .field("Lower positive", &format_grants(card_lower_positive(card)))
        .field("Lower negative", &format_grants(card_lower_negative(card)))
        .field("Upper positive", &format_grants(card_upper_positive(card)))
        .field("Upper negative", &format_grants(card_upper_negative(card)));

    fields.build()
}

fn card_id(card: &StoredCard) -> &Uuid {
    match card {
        StoredCard::Concrete(card) => &card.card_id,
        StoredCard::Polymorphic(card) => &card.card_id,
    }
}

fn card_parent_ids(card: &StoredCard) -> &[Uuid] {
    match card {
        StoredCard::Concrete(card) => &card.parent_ids,
        StoredCard::Polymorphic(card) => &card.parent_ids,
    }
}

fn card_parent_count(card: &StoredCard) -> usize {
    card_parent_ids(card).len()
}

fn card_kind(card: &StoredCard) -> &'static str {
    match card {
        StoredCard::Concrete(_) => "Concrete",
        StoredCard::Polymorphic(_) => "Polymorphic",
    }
}

fn card_system(card: &StoredCard) -> bool {
    match card {
        StoredCard::Concrete(card) => card.system_card,
        StoredCard::Polymorphic(card) => card.system_card,
    }
}

fn card_managed_by(card: &StoredCard) -> String {
    match card {
        StoredCard::Concrete(card) => match &card.managed_by {
            Some(CardManagedBy::AccountRoot(managed_by)) => {
                format!("account root {}", managed_by.account_id)
            }
            Some(CardManagedBy::EnvironmentDefault(managed_by)) => {
                format!("environment default {}", managed_by.environment_id)
            }
            Some(CardManagedBy::PermissionShare(managed_by)) => {
                format!("permission share {}", managed_by.permission_share_id)
            }
            Some(CardManagedBy::AgentInitial(managed_by)) => format!(
                "agent initial {} rev {} {}",
                managed_by.component_id, managed_by.component_revision, managed_by.agent_type
            ),
            Some(CardManagedBy::ComponentInitial(managed_by)) => format!(
                "component initial {} rev {}",
                managed_by.component_id, managed_by.component_revision
            ),
            Some(CardManagedBy::RuntimeDerived(managed_by)) => format!(
                "runtime derived {} {} invocation {} oplog {}",
                managed_by.environment_id,
                managed_by.agent_id,
                managed_by.invocation_key,
                managed_by.oplog_index
            ),
            None => "(none)".to_string(),
        },
        StoredCard::Polymorphic(_) => "(not stored on polymorphic cards)".to_string(),
    }
}

fn card_created_at(card: &StoredCard) -> String {
    match card {
        StoredCard::Concrete(card) => card.created_at.to_string(),
        StoredCard::Polymorphic(card) => card.created_at.to_string(),
    }
}

fn card_expires_at(card: &StoredCard) -> String {
    match card {
        StoredCard::Concrete(card) => card
            .expires_at
            .map(|expires_at| expires_at.to_string())
            .unwrap_or_else(|| "never".to_string()),
        StoredCard::Polymorphic(card) => card
            .expires_at
            .map(|expires_at| expires_at.to_string())
            .unwrap_or_else(|| "never".to_string()),
    }
}

fn card_lower_positive(card: &StoredCard) -> &[String] {
    match card {
        StoredCard::Concrete(card) => &card.lower_positive,
        StoredCard::Polymorphic(card) => &card.lower_positive,
    }
}

fn card_lower_negative(card: &StoredCard) -> &[String] {
    match card {
        StoredCard::Concrete(card) => &card.lower_negative,
        StoredCard::Polymorphic(card) => &card.lower_negative,
    }
}

fn card_upper_positive(card: &StoredCard) -> &[String] {
    match card {
        StoredCard::Concrete(card) => &card.upper_positive,
        StoredCard::Polymorphic(card) => &card.upper_positive,
    }
}

fn card_upper_negative(card: &StoredCard) -> &[String] {
    match card {
        StoredCard::Concrete(card) => &card.upper_negative,
        StoredCard::Polymorphic(card) => &card.upper_negative,
    }
}

fn card_grant_count(card: &StoredCard) -> usize {
    card_lower_positive(card).len()
        + card_lower_negative(card).len()
        + card_upper_positive(card).len()
        + card_upper_negative(card).len()
}

fn format_ids(ids: &[Uuid]) -> String {
    if ids.is_empty() {
        "(none)".to_string()
    } else {
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::cli_output::to_structured_output_value;
    use golem_common::model::card::CardId;
    use std::str::FromStr;
    use test_r::test;

    const LOWER_POSITIVE: &str = "filesystem(?agent) @ * : read : /data/**";
    const LOWER_NEGATIVE: &str = "filesystem(?agent) @ * : write : /data/secret/**";
    const UPPER_POSITIVE: &str = "filesystem(?agent) @ * : read : /**";
    const UPPER_NEGATIVE: &str = "filesystem(?agent) @ * : delete : /**";
    const COMPONENT_ID: Uuid = Uuid::from_u128(0x2334);
    const AGENT_ID: Uuid = Uuid::from_u128(0x7);

    fn patterns(grants: &[&str]) -> Vec<PolymorphicPermissionPattern> {
        grants
            .iter()
            .map(|grant| PolymorphicPermissionPattern::from_str(grant).unwrap())
            .collect()
    }

    /// The text that the server stores and returns for `grant`.
    fn rendered(grant: &str) -> String {
        PolymorphicPermissionPattern::from_str(grant)
            .unwrap()
            .render()
            .unwrap()
    }

    fn declared_card(component_revision: u64) -> DeclaredInitialCard {
        let card = PolymorphicCard {
            card_id: CardId(Uuid::from_u128(0xca4d)),
            parent_ids: vec![CardId(Uuid::from_u128(0x9a4e))],
            lower_positive: patterns(&[LOWER_POSITIVE]),
            lower_negative: patterns(&[LOWER_NEGATIVE]),
            upper_positive: patterns(&[UPPER_POSITIVE]),
            upper_negative: patterns(&[UPPER_NEGATIVE]),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: None,
            system_card: false,
        };
        DeclaredInitialCard::new(
            &AgentTypeName("CounterAgent".to_string()),
            &ComponentName("app:counter".to_string()),
            ComponentId(COMPONENT_ID),
            ComponentRevision::new(component_revision).unwrap(),
            &card,
        )
        .unwrap()
    }

    fn update(target_revision: u64) -> ActorRevisionUpdate {
        ActorRevisionUpdate {
            timestamp: "2026-12-20T10:00:00Z".parse().unwrap(),
            target_revision,
        }
    }

    fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
        fields
            .iter()
            .find(|(field_name, _)| field_name == name)
            .map(|(_, value)| value.as_str())
    }

    fn text_of(view: &AgentInitialCardAtCreationView) -> String {
        let fields = view
            .fields()
            .into_iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{}\n{fields}", view.message())
    }

    fn json_note(value: &serde_json::Value) -> &str {
        value["note"].as_str().expect("the JSON output has no note")
    }

    #[test]
    fn a_declared_card_keeps_the_revision_and_the_four_grant_lists_without_a_card_id() {
        let card = declared_card(3);

        assert_eq!(
            card,
            DeclaredInitialCard {
                agent_type: "CounterAgent".to_string(),
                component_name: "app:counter".to_string(),
                component_id: COMPONENT_ID,
                component_revision: 3,
                lower_positive: vec![rendered(LOWER_POSITIVE)],
                lower_negative: vec![rendered(LOWER_NEGATIVE)],
                upper_positive: vec![rendered(UPPER_POSITIVE)],
                upper_negative: vec![rendered(UPPER_NEGATIVE)],
            }
        );
        let json = serde_json::to_value(&card).unwrap();
        assert!(json.get("cardId").is_none(), "{json}");
        assert!(json.get("parentIds").is_none(), "{json}");
    }

    #[test]
    fn the_text_of_a_declared_card_names_the_actor_type_the_component_revision_and_the_grants() {
        let card = declared_card(3);
        let fields = card.fields();

        assert!(
            card.message().contains("CounterAgent"),
            "{}",
            card.message()
        );
        assert_eq!(
            field(&fields, "Component"),
            Some(format!("app:counter ({COMPONENT_ID})").as_str())
        );
        assert_eq!(field(&fields, "Component revision"), Some("3"));
        for (name, grant) in [
            ("Lower positive", LOWER_POSITIVE),
            ("Lower negative", LOWER_NEGATIVE),
            ("Upper positive", UPPER_POSITIVE),
            ("Upper negative", UPPER_NEGATIVE),
        ] {
            assert_eq!(
                field(&fields, name),
                Some(rendered(grant).as_str()),
                "{name}"
            );
        }
        assert!(field(&fields, "Card ID").is_none());
    }

    #[test]
    fn the_deployment_view_says_in_text_and_json_that_it_shows_declarations_of_viewable_components()
    {
        let view = DeploymentInitialCardsView::new(5, vec![declared_card(3)]);

        let text = view.header_lines().join("\n");
        assert!(text.contains("deployment 5"), "{text}");
        assert!(text.contains(DECLARED_NOT_WALLET), "{text}");
        assert!(text.contains(ONLY_VIEWABLE_COMPONENTS), "{text}");

        let json = to_structured_output_value(view).unwrap();
        assert_eq!(json["$type"], "card.list.deployment");
        assert_eq!(json["deploymentRevision"], 5);
        assert_eq!(json["onlyViewableComponents"], true);
        assert!(json_note(&json).contains(DECLARED_NOT_WALLET), "{json}");
        assert!(
            json_note(&json).contains(ONLY_VIEWABLE_COMPONENTS),
            "{json}"
        );
        assert_eq!(json["cards"][0]["componentRevision"], 3);
    }

    #[test]
    fn an_empty_deployment_view_still_says_that_only_viewable_components_are_listed() {
        let view = DeploymentInitialCardsView::new(5, Vec::new());

        let text = view.header_lines().join("\n");
        assert!(text.contains(ONLY_VIEWABLE_COMPONENTS), "{text}");
        assert!(text.contains("No initial card"), "{text}");

        let json = to_structured_output_value(view).unwrap();
        assert_eq!(json["onlyViewableComponents"], true);
        assert!(
            json_note(&json).contains(ONLY_VIEWABLE_COMPONENTS),
            "{json}"
        );
        assert_eq!(json["cards"], serde_json::json!([]));
    }

    #[test]
    fn the_creation_view_says_in_text_and_json_that_it_is_the_creation_revision_and_not_the_wallet()
    {
        let view =
            AgentInitialCardAtCreationView::new(AGENT_ID, false, 1, Vec::new(), declared_card(1));

        let text = text_of(&view);
        assert!(text.contains("created with"), "{text}");
        assert!(text.contains("not the current wallet"), "{text}");
        assert!(text.contains(INITIAL_CARD_ONLY), "{text}");
        assert!(!text.contains("fork"), "{text}");
        assert!(field(&view.fields(), "Current revision").is_none());

        let json = to_structured_output_value(view).unwrap();
        assert_eq!(json["$type"], "card.list.at-creation");
        assert_eq!(json["agentId"], AGENT_ID.to_string());
        assert_eq!(json["forked"], false);
        assert_eq!(json["currentRevision"], 1);
        assert_eq!(json["card"]["componentRevision"], 1);
        assert!(
            json_note(&json).contains("not the current wallet"),
            "{json}"
        );
        assert!(json_note(&json).contains(INITIAL_CARD_ONLY), "{json}");
        assert!(json["card"].get("cardId").is_none(), "{json}");
    }

    #[test]
    fn the_creation_view_of_an_updated_actor_names_the_revision_that_runs_now_and_the_updates() {
        let view = AgentInitialCardAtCreationView::new(
            AGENT_ID,
            false,
            2,
            vec![update(2)],
            declared_card(1),
        );

        let fields = view.fields();
        assert_eq!(field(&fields, "Created with revision"), Some("1"));
        let current = field(&fields, "Current revision").expect("no current revision line");
        assert!(current.starts_with('2'), "{current}");
        let updates = field(&fields, "Successful updates").expect("no update line");
        assert!(updates.contains("2026-12-20T10:00:00"), "{updates}");
        assert!(updates.contains("revision 2"), "{updates}");

        let json = to_structured_output_value(view).unwrap();
        assert_eq!(json["currentRevision"], 2);
        assert_eq!(json["card"]["componentRevision"], 1);
        assert_eq!(json["successfulUpdates"][0]["targetRevision"], 2);
        assert!(json_note(&json).contains("revision 2"), "{json}");
    }

    #[test]
    fn the_creation_view_of_a_fork_says_that_the_revision_is_the_one_of_the_original_actor() {
        let view =
            AgentInitialCardAtCreationView::new(AGENT_ID, true, 1, Vec::new(), declared_card(1));

        let text = text_of(&view);
        assert!(text.contains("fork"), "{text}");
        assert!(text.contains("original actor"), "{text}");
        assert!(!text.contains("this actor was created with"), "{text}");
        let fields = view.fields();
        assert_eq!(
            field(&fields, "Original actor created with revision"),
            Some("1")
        );
        assert!(field(&fields, "Created with revision").is_none());

        let json = to_structured_output_value(view).unwrap();
        assert_eq!(json["forked"], true);
        assert!(json_note(&json).contains("fork"), "{json}");
        assert!(json_note(&json).contains("original actor"), "{json}");
    }
}

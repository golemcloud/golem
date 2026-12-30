use super::WalletReplayConfig;
use futures::future::{Either, select};
use golem_rust::agentic::Config;
use golem_rust::bindings::golem::agent::host;
use golem_rust::{PromiseId, agent_definition, agent_implementation};
use raw_permissions::golem::permissions::{revoke, types, wallet};

/// Raw `golem:permissions` calls through this component's own bindings: the
/// tests name wallet cards by id, which the typed `golem_rust::permissions`
/// API never reveals.
mod raw_permissions {
    wit_bindgen::generate!({
        inline: "
            package golem-it:raw-permissions;

            world raw-permissions {
                import golem:permissions/types@0.1.0;
                import golem:permissions/wallet@0.1.0;
                import golem:permissions/revoke@0.1.0;
            }
        ",
        path: "../../sdks/rust/golem-rust/wit",
        with: {
            "golem:core/types@2.0.0": golem_rust::schema::wit::wire,
        },
        generate_all,
    });
}

/// The cards of this agent's wallet, of every kind.
async fn wallet_cards() -> impl Iterator<Item = golem_rust::schema::wit::wire::PermissionCard> {
    wallet::self_wallet()
        .await
        .into_iter()
        .map(|card| match card {
            types::WalletCard::Concrete(card)
            | types::WalletCard::Template(card)
            | types::WalletCard::Scope(card) => card,
        })
}

/// The first card of this agent's wallet whose id is `id`.
async fn wallet_card(
    id: &golem_rust::golem_schema::CardId,
) -> Option<golem_rust::schema::wit::wire::PermissionCard> {
    for card in wallet_cards().await {
        if &golem_rust::golem_schema::CardId::from(types::id(&card).await) == id {
            return Some(card);
        }
    }
    None
}

#[agent_definition(serial = true)]
pub trait WalletReplayProbe {
    fn new(name: String, #[agent_config] _config: Config<WalletReplayConfig>) -> Self;
    async fn create_release_promise(&self) -> PromiseId;
    async fn cancel_then_read_config(&self, release: PromiseId) -> (String, bool);
}

pub struct WalletReplayProbeImpl;

#[agent_implementation]
impl WalletReplayProbe for WalletReplayProbeImpl {
    fn new(_name: String, #[agent_config] _config: Config<WalletReplayConfig>) -> Self {
        Self
    }

    async fn create_release_promise(&self) -> PromiseId {
        golem_rust::create_promise().await
    }

    async fn cancel_then_read_config(&self, release: PromiseId) -> (String, bool) {
        {
            let promise = Box::pin(golem_rust::await_promise(&release));
            let clock = Box::pin(golem_rust::wasip3::clocks::monotonic_clock::wait_until(0));
            match select(promise, clock).await {
                Either::Left(_) => panic!("the release promise must remain incomplete"),
                Either::Right(((), promise)) => drop(promise),
            }
        }
        println!("wallet-replay-accessor-dropped");

        let probe = Config::<WalletReplayConfig>::config_entries()
            .into_iter()
            .find(|entry| entry.path == ["probe"])
            .unwrap();
        let probe_expected = golem_rust::encode_schema_graph(&probe.value_type).unwrap();
        let decision = host::get_config_value(&["probe".to_string()], &probe_expected)
            .map(|_| "allowed".to_string())
            .unwrap_or_else(|error| format!("{error:?}"));
        let expected = golem_rust::encode_schema_graph(
            &golem_rust::schema::try_into_schema_graph::<Option<String>>().unwrap(),
        )
        .unwrap();
        let control = host::get_config_value(&["control".to_string()], &expected)
            .map(|value| {
                matches!(
                    golem_rust::decode_schema_value(value).unwrap(),
                    golem_rust::SchemaValue::Option { inner: None }
                )
            })
            .unwrap_or(false);
        (decision, control)
    }
}

#[derive(golem_rust::ConfigSchema)]
pub struct WalletSnapshotConfig {
    pub probe: Option<String>,
    pub control: Option<String>,
}

#[agent_definition(snapshotting = "enabled", serial = true)]
pub trait WalletSnapshotProbe {
    fn new(name: String, #[agent_config] _config: Config<WalletSnapshotConfig>) -> Self;
    fn arm_snapshot_change(
        &self,
        card: golem_rust::golem_schema::CardId,
        target: Option<golem_rust::AgentId>,
    );
    async fn observe(&self, card: golem_rust::golem_schema::CardId) -> (bool, u64, bool, bool);
}

pub struct WalletSnapshotProbeImpl {
    change: std::cell::RefCell<
        Option<(
            golem_rust::golem_schema::CardId,
            Option<golem_rust::AgentId>,
        )>,
    >,
}

#[agent_implementation]
impl WalletSnapshotProbe for WalletSnapshotProbeImpl {
    fn new(_name: String, #[agent_config] _config: Config<WalletSnapshotConfig>) -> Self {
        Self {
            change: std::cell::RefCell::new(None),
        }
    }

    fn arm_snapshot_change(
        &self,
        card: golem_rust::golem_schema::CardId,
        target: Option<golem_rust::AgentId>,
    ) {
        *self.change.borrow_mut() = Some((card, target));
    }

    async fn observe(&self, card: golem_rust::golem_schema::CardId) -> (bool, u64, bool, bool) {
        let present = wallet_card(&card).await.is_some();
        let generation = wallet::self_version().await.generation;
        let expected = golem_rust::encode_schema_graph(
            &golem_rust::schema::try_into_schema_graph::<Option<String>>().unwrap(),
        )
        .unwrap();
        let denied = host::get_config_value(&["probe".to_string()], &expected).is_err();
        let control = host::get_config_value(&["control".to_string()], &expected).is_ok();
        (present, generation, denied, control)
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        let change = self.change.borrow_mut().take();
        if let Some((id, target)) = change {
            let card = wallet_card(&id)
                .await
                .expect("the save-hook card must be installed");
            if let Some(target) = target {
                wallet::install_card(card, types::Holder::Agent((&target).into()))
                    .await
                    .map_err(|error| format!("{error:?}"))?;
            } else {
                let count = revoke::revoke_card(card)
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                assert_eq!(count, 1);
            }
        }
        Ok(Vec::new())
    }

    async fn load_snapshot(
        _bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Ok(Self {
            change: std::cell::RefCell::new(None),
        })
    }
}

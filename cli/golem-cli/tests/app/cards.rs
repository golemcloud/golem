use super::initial_cards::{has_resource, write_counter_agent_card};
use super::remote_releases::{create_registry_user, registry_client};
use crate::Tracing;
use crate::app::{Output, TestContext, cmd, flag};
use golem_cli::config::{AuthenticationConfig, Config, Profile, ProfileName};
use golem_cli::fs;
use golem_cli::model::card::{
    AgentInitialCardAtCreationView, CardGetView, CardListView, CardRevokeView,
    DeploymentInitialCardsView,
};
use golem_client::api::{RegistryServiceClient, WorkerClient, WorkerClientLive};
use golem_client::model::{ForkWorkerRequest, StoredCard};
use golem_client::{Context, Security};
use golem_common::model::permission_share::{
    PermissionShareCreation, PermissionShareData, PermissionShareName,
};
use reqwest_middleware::ClientBuilder;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeSet;
use test_r::{inherit_test_dep, test, timeout};
use url::Url;
use uuid::Uuid;

inherit_test_dep!(Tracing);

const AGENT_ID_READ: &str = "env(?agent) @ ?agent : read : GOLEM_AGENT_ID";
const AGENT_TYPE_READ: &str = "env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE";
const FIRST_READ: &str = "filesystem(?agent) @ ?agent : read : /first-deployment/**";
const FIRST_RESOURCE: &str = ": read : /first-deployment/**";
const SECOND_READ: &str = "filesystem(?agent) @ ?agent : read : /second-deployment/**";
const SECOND_RESOURCE: &str = ": read : /second-deployment/**";
const ONLY_VIEWABLE: &str = "Only components that you may view are listed.";

fn card_id(card: &StoredCard) -> Uuid {
    match card {
        StoredCard::Concrete(card) => card.card_id,
        StoredCard::Polymorphic(card) => card.card_id,
    }
}

#[test]
#[timeout("10m")]
async fn card_management_works_against_a_live_server(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "card-management";
    let agent_name = "CounterAgent(\"cards\")";

    ctx.start_server().await;
    let output = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(output.success_or_dump());
    ctx.cd(app_name);
    let output = ctx.cli([cmd::DEPLOY, flag::YES]).await;
    assert!(output.success_or_dump());
    let output = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, agent_name, "increment"])
        .await;
    assert!(output.success_or_dump());

    let output = ctx
        .cli([
            "card",
            cmd::LIST,
            "--include-agent-initials",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(output.success_or_dump());
    let account_cards = output
        .stdout_json::<CardListView>()
        .into_iter()
        .next()
        .expect("card list produced no JSON output");
    assert_eq!(account_cards.cards.len(), 2);

    let output = ctx
        .cli([
            "card",
            cmd::LIST,
            "--agent",
            agent_name,
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(output.success_or_dump());
    let wallet = output
        .stdout_json::<CardListView>()
        .into_iter()
        .next()
        .expect("agent wallet list produced no JSON output");
    assert_eq!(wallet.cards.len(), 1);
    let initial_card_id = card_id(&wallet.cards[0]);
    assert!(
        account_cards
            .cards
            .iter()
            .any(|card| card_id(card) == initial_card_id)
    );
    let component_card_id = account_cards
        .cards
        .iter()
        .map(card_id)
        .find(|id| *id != initial_card_id)
        .expect("account card list did not contain a distinct component initial card");

    let initial_card_id_string = initial_card_id.to_string();
    let output = ctx
        .cli([
            "card",
            cmd::GET,
            &initial_card_id_string,
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(output.success_or_dump());
    let card = output
        .stdout_json::<CardGetView>()
        .into_iter()
        .next()
        .expect("card get produced no JSON output");
    assert_eq!(card_id(&card.0), initial_card_id);

    let output = ctx
        .cli([
            flag::YES,
            "card",
            "revoke",
            &initial_card_id_string,
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(output.success_or_dump());
    let revoked = output
        .stdout_json::<CardRevokeView>()
        .into_iter()
        .next()
        .expect("card revoke produced no JSON output");
    assert_eq!(revoked.revoked_card_ids, vec![initial_card_id]);

    let output = ctx
        .cli([
            "card",
            cmd::LIST,
            "--include-agent-initials",
            flag::FORMAT,
            "json",
        ])
        .await;
    assert!(output.success_or_dump());
    let account_cards = output
        .stdout_json::<CardListView>()
        .into_iter()
        .next()
        .expect("card list after revoke produced no JSON output");
    assert_eq!(account_cards.cards.len(), 1);
    assert_eq!(card_id(&account_cards.cards[0]), component_card_id);
}

/// A later deployment changes the card of CounterAgent, and the actor is updated to it. Each
/// deployment still shows its own declaration; `--at-creation` shows the card of the revision that
/// the actor was created with and says which revision runs now; the wallet shows the new card in
/// the same view as before; and a fork says that its revision is the one of the original actor.
#[test]
#[timeout("30m")]
async fn card_list_shows_the_cards_that_past_deployments_and_the_creation_revision_declared(
    _tracing: &Tracing,
) {
    let mut ctx = TestContext::new();
    let app_name = "past-cards";
    let actor = "CounterAgent(\"history\")";

    ctx.start_server().await;
    let output = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(output.success_or_dump());
    ctx.cd(app_name);
    let manifest = fs::read_to_string(ctx.cwd_path_join("golem.yaml")).unwrap();

    write_counter_agent_card(
        &ctx,
        &manifest,
        &[FIRST_READ, AGENT_ID_READ, AGENT_TYPE_READ],
    );
    let first_deployment = deploy(&ctx).await;
    let output = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, actor, "increment"])
        .await;
    assert!(output.success_or_dump());
    let created = actor_metadata(&ctx, actor).await;
    let created_revision = created["componentRevision"].as_u64().unwrap();

    write_counter_agent_card(
        &ctx,
        &manifest,
        &[SECOND_READ, AGENT_ID_READ, AGENT_TYPE_READ],
    );
    let second_deployment = deploy(&ctx).await;
    assert_ne!(first_deployment, second_deployment);

    // Each deployment shows what it declared, not what the current deployment declares.
    let first = deployment_cards(&ctx, &[], first_deployment).await;
    let grants = counter_agent_grants(&first);
    assert!(
        has_resource(&grants, FIRST_RESOURCE) && !has_resource(&grants, SECOND_RESOURCE),
        "{first:?}"
    );
    let second = deployment_cards(&ctx, &[], second_deployment).await;
    let grants = counter_agent_grants(&second);
    assert!(
        has_resource(&grants, SECOND_RESOURCE) && !has_resource(&grants, FIRST_RESOURCE),
        "{second:?}"
    );
    let first_deployment_text = first_deployment.to_string();
    let text = ctx
        .cli(["card", cmd::LIST, "--deployment", &first_deployment_text])
        .await;
    assert!(text.success_or_dump());
    for line in [
        format!("Initial cards that deployment {first_deployment} declared"),
        "not the current wallet of an actor".to_string(),
        ONLY_VIEWABLE.to_string(),
        "/first-deployment/**".to_string(),
    ] {
        assert!(contains(&text, &line), "the text output has no {line:?}");
    }

    // After an update, the creation view still shows the card of the creation revision.
    let updated_revision = created_revision + 1;
    let updated_revision_text = updated_revision.to_string();
    let output = ctx
        .cli([
            cmd::AGENT,
            "update",
            actor,
            "automatic",
            &updated_revision_text,
            "--await",
        ])
        .await;
    assert!(output.success_or_dump());
    assert_eq!(
        actor_metadata(&ctx, actor).await["componentRevision"],
        updated_revision
    );

    let at_creation = initial_card_at_creation(&ctx, &[], actor).await;
    assert!(!at_creation.forked);
    assert_eq!(at_creation.card.agent_type, "CounterAgent");
    assert_eq!(at_creation.card.component_revision, created_revision);
    assert_eq!(at_creation.current_revision, updated_revision);
    assert_eq!(
        at_creation
            .successful_updates
            .iter()
            .map(|update| update.target_revision)
            .collect::<Vec<_>>(),
        vec![updated_revision]
    );
    let grants = &at_creation.card.lower_positive;
    assert!(
        has_resource(grants, FIRST_RESOURCE) && !has_resource(grants, SECOND_RESOURCE),
        "{at_creation:?}"
    );
    assert!(
        at_creation
            .note
            .contains(&format!("The actor runs revision {updated_revision} now.")),
        "{}",
        at_creation.note
    );

    // The wallet holds the card of the new revision, in the same view as before.
    let output = ctx
        .cli(["card", cmd::LIST, "--actor", actor, flag::FORMAT, "json"])
        .await;
    assert!(output.success_or_dump());
    let wallet = first_document::<Value>(&output);
    assert_eq!(wallet["$type"], "card.list");
    assert_eq!(
        wallet
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["$type", "cards"])
    );
    let cards = wallet["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1, "{wallet}");
    let grants = strings(&cards[0]["lowerPositive"]);
    assert!(
        has_resource(&grants, SECOND_RESOURCE) && !has_resource(&grants, FIRST_RESOURCE),
        "{wallet}"
    );

    // A fork copies the first oplog entry of its source.
    let fork = fork(&ctx, actor, &created).await;
    let forked = initial_card_at_creation(&ctx, &[], &fork).await;
    assert!(forked.forked);
    assert_eq!(forked.card.component_revision, created_revision);
    assert!(
        forked.note.contains("This actor is a fork"),
        "{}",
        forked.note
    );
    let text = ctx
        .cli(["card", cmd::LIST, "--actor", &fork, "--at-creation"])
        .await;
    assert!(text.success_or_dump());
    assert!(contains(&text, "This actor is a fork"));
    assert!(contains(&text, "Original actor created with revision"));
}

/// Readers that may not view the component, or may not read the oplog, are refused, and the
/// output has no grants. The deployment view lists only the components that a reader may view,
/// and says so, also when the list is empty.
#[test]
#[timeout("30m")]
async fn card_list_history_views_show_only_what_the_reader_may_view(_tracing: &Tracing) {
    let mut ctx = TestContext::new();
    let app_name = "past-card-readers";
    let first_component = format!("{app_name}:rust-main");
    let second_component = format!("{app_name}:second");
    let actor = "CounterAgent(\"readers\")";

    ctx.start_server().await;
    let output = ctx
        .cli([flag::YES, cmd::NEW, app_name, flag::TEMPLATE, "rust"])
        .await;
    assert!(output.success_or_dump());
    ctx.cd(app_name);
    let output = ctx
        .cli([
            flag::YES,
            cmd::NEW,
            ".",
            flag::TEMPLATE,
            "rust/snapshotting",
            flag::COMPONENT_NAME,
            &second_component,
        ])
        .await;
    assert!(output.success_or_dump());
    let manifest = fs::read_to_string(ctx.cwd_path_join("golem.yaml")).unwrap();
    write_counter_agent_card(
        &ctx,
        &manifest,
        &[FIRST_READ, AGENT_ID_READ, AGENT_TYPE_READ],
    );
    let deployment = deploy(&ctx).await;
    let output = ctx
        .cli([flag::YES, cmd::AGENT, cmd::INVOKE, actor, "increment"])
        .await;
    assert!(output.success_or_dump());
    let metadata = actor_metadata(&ctx, actor).await;
    let actor_id = metadata["agentId"].as_str().unwrap().to_string();
    let environment_id = uuid(&metadata["environmentId"]);

    // The owner sees the cards of both components.
    let owners = deployment_cards(&ctx, &[], deployment).await;
    assert_eq!(
        component_names(&owners),
        BTreeSet::from([first_component.clone(), second_component.clone()]),
        "{owners:?}"
    );

    let all_reads = reader(&ctx, environment_id, "all-reads", |prefix, reader| {
        [
            environment_reads(prefix, reader),
            vec![
                format!("component({prefix}/*) @ {reader} : view : *"),
                agent_view(prefix, reader),
                oplog_read(prefix, reader),
            ],
        ]
        .concat()
    })
    .await;
    let no_component_view = reader(
        &ctx,
        environment_id,
        "no-component-view",
        |prefix, reader| {
            [
                environment_reads(prefix, reader),
                vec![agent_view(prefix, reader), oplog_read(prefix, reader)],
            ]
            .concat()
        },
    )
    .await;
    let no_oplog_read = reader(&ctx, environment_id, "no-oplog-read", |prefix, reader| {
        [
            environment_reads(prefix, reader),
            vec![
                format!("component({prefix}/*) @ {reader} : view : *"),
                agent_view(prefix, reader),
            ],
        ]
        .concat()
    })
    .await;
    let one_component = reader(&ctx, environment_id, "one-component", |prefix, reader| {
        [
            environment_reads(prefix, reader),
            vec![format!(
                "component({prefix}/{first_component}) @ {reader} : view : *"
            )],
        ]
        .concat()
    })
    .await;

    // The reader with all reads sees the initial card at creation, so the refusals below come
    // from the missing grants.
    let card = initial_card_at_creation(&ctx, &all_reads, &actor_id).await;
    assert!(
        has_resource(&card.card.lower_positive, FIRST_RESOURCE),
        "{card:?}"
    );
    for (refused_reader, missing) in [
        (&no_component_view, "component : view"),
        (&no_oplog_read, "oplog : read"),
    ] {
        let output = ctx
            .cli(refused_reader.iter().map(String::as_str).chain([
                "card",
                cmd::LIST,
                "--actor",
                &actor_id,
                "--at-creation",
            ]))
            .await;
        assert!(
            !output.success(),
            "a reader without {missing} got the initial card at creation"
        );
        for grant_text in ["/first-deployment/**", "Lower positive", "lowerPositive"] {
            assert!(
                !contains(&output, grant_text),
                "the refusal for a reader without {missing} shows {grant_text:?}"
            );
        }
    }

    // The deployment view lists only the components that the reader may view, and says so.
    let viewable = deployment_cards(&ctx, &one_component, deployment).await;
    assert!(viewable.only_viewable_components);
    assert_eq!(
        component_names(&viewable),
        BTreeSet::from([first_component.clone()]),
        "{viewable:?}"
    );
    assert!(viewable.note.contains(ONLY_VIEWABLE), "{}", viewable.note);

    let none = deployment_cards(&ctx, &no_component_view, deployment).await;
    assert!(none.cards.is_empty(), "{none:?}");
    assert!(none.only_viewable_components);
    assert!(none.note.contains(ONLY_VIEWABLE), "{}", none.note);
    let deployment_text = deployment.to_string();
    let text = ctx
        .cli(no_component_view.iter().map(String::as_str).chain([
            "card",
            cmd::LIST,
            "--deployment",
            &deployment_text,
        ]))
        .await;
    assert!(text.success_or_dump());
    assert!(contains(&text, ONLY_VIEWABLE));
    assert!(contains(&text, "No initial card to show."));
}

/// Deploys the application and returns the new deployment revision.
async fn deploy(ctx: &TestContext) -> u64 {
    let output = ctx
        .cli([flag::FORMAT, "json", cmd::DEPLOY, flag::YES])
        .await;
    assert!(output.success_or_dump());
    output
        .stdout_json::<Value>()
        .iter()
        .find(|document| document["$type"] == "deploy.deployment")
        .and_then(|document| document["deployment"]["revision"].as_u64())
        .expect("the deploy output has no deployment revision")
}

async fn actor_metadata(ctx: &TestContext, actor: &str) -> Value {
    let output = ctx
        .cli([cmd::AGENT, cmd::GET, actor, flag::FORMAT, "json"])
        .await;
    assert!(output.success_or_dump());
    output
        .stdout_json::<Value>()
        .into_iter()
        .find(|document| document["$type"] == "agent.get")
        .expect("the agent get output has no agent.get document")["metadata"]
        .clone()
}

/// `card list --deployment`, with the arguments of a reader profile in front, or none for the
/// owner.
async fn deployment_cards(
    ctx: &TestContext,
    profile: &[String],
    deployment: u64,
) -> DeploymentInitialCardsView {
    let deployment = deployment.to_string();
    let output = ctx
        .cli(profile.iter().map(String::as_str).chain([
            "card",
            cmd::LIST,
            "--deployment",
            &deployment,
            flag::FORMAT,
            "json",
        ]))
        .await;
    assert!(output.success_or_dump());
    first_document(&output)
}

/// `card list --actor <actor> --at-creation`, with the arguments of a reader profile in front, or
/// none for the owner.
async fn initial_card_at_creation(
    ctx: &TestContext,
    profile: &[String],
    actor: &str,
) -> AgentInitialCardAtCreationView {
    let output = ctx
        .cli(profile.iter().map(String::as_str).chain([
            "card",
            cmd::LIST,
            "--actor",
            actor,
            "--at-creation",
            flag::FORMAT,
            "json",
        ]))
        .await;
    assert!(output.success_or_dump());
    first_document(&output)
}

/// Forks the actor at its last oplog entry and returns the ID of the fork.
async fn fork(ctx: &TestContext, actor: &str, metadata: &Value) -> String {
    let output = ctx
        .cli([cmd::AGENT, "oplog", actor, flag::FORMAT, "json"])
        .await;
    assert!(output.success_or_dump());
    let last_index = output
        .stdout_json::<Value>()
        .iter()
        .filter(|document| document["$type"] == "agent.oplog")
        .filter_map(|document| document["index"].as_u64())
        .max()
        .expect("the actor has no oplog entries");
    let client = WorkerClientLive {
        context: Context {
            client: ClientBuilder::new(reqwest::Client::new()).build(),
            base_url: router_url(ctx),
            security_token: Security::Bearer(golem_client::LOCAL_WELL_KNOWN_TOKEN.to_string()),
        },
    };
    client
        .fork_worker(
            &uuid(&metadata["environmentId"]),
            &uuid(&metadata["agentId"]),
            None,
            &ForkWorkerRequest {
                oplog_index_cutoff: last_index,
            },
        )
        .await
        .unwrap()
        .agent_id
        .to_string()
}

/// Creates an account that gets the owner's environment through a permission share with the
/// grants that `grants(environment path, reader email)` gives, and a CLI profile for it. Returns
/// the arguments that select the profile and the environment.
async fn reader(
    ctx: &TestContext,
    environment_id: Uuid,
    label: &str,
    grants: impl Fn(&str, &str) -> Vec<String>,
) -> Vec<String> {
    let router = router_url(ctx);
    let admin = registry_client(&router, golem_client::LOCAL_WELL_KNOWN_TOKEN);
    let environment = admin.get_environment(&environment_id).await.unwrap();
    let reader = create_registry_user(&admin, &router, label).await.unwrap();
    let prefix = format!(
        "{}/{}/{}",
        environment.owner_account_email.as_str(),
        environment.application_name.0,
        environment.name.0
    );
    admin
        .create_permission_share(
            &environment.owner_account_id.0,
            &PermissionShareCreation {
                target_account_email: reader.account_email.clone(),
                name: PermissionShareName(label.to_string()),
                data: PermissionShareData {
                    lower_positive: grants(&prefix, reader.account_email.as_str()),
                    lower_negative: vec![],
                    upper_positive: vec![],
                    upper_negative: vec![],
                },
            },
        )
        .await
        .unwrap();
    assert!(
        Config::add_profile(
            ProfileName(label.to_string()),
            Profile {
                custom_url: Some(router),
                custom_worker_url: None,
                allow_insecure: false,
                config: Default::default(),
                auth: AuthenticationConfig::static_token(reader.token.secret().to_string()),
            },
            false,
            ctx.config_dir.path(),
        )
        .unwrap()
    );
    vec![
        "--profile".to_string(),
        label.to_string(),
        "-E".to_string(),
        prefix,
    ]
}

fn environment_reads(prefix: &str, reader: &str) -> Vec<String> {
    vec![
        format!("environment({prefix}) @ {reader} : view :"),
        format!("environment({prefix}) @ {reader} : view-deployment :"),
        format!("environment({prefix}) @ {reader} : view-agent-types :"),
    ]
}

fn agent_view(prefix: &str, reader: &str) -> String {
    format!("agent({prefix}/*/*) @ {reader} : view : *")
}

fn oplog_read(prefix: &str, reader: &str) -> String {
    format!("oplog({prefix}/*/*) @ {reader} : read : *")
}

fn router_url(ctx: &TestContext) -> Url {
    Url::parse(&format!("http://localhost:{}", ctx.router_port())).unwrap()
}

fn counter_agent_grants(view: &DeploymentInitialCardsView) -> Vec<String> {
    view.cards
        .iter()
        .find(|card| card.agent_type == "CounterAgent")
        .unwrap_or_else(|| panic!("no CounterAgent card: {view:?}"))
        .lower_positive
        .clone()
}

fn component_names(view: &DeploymentInitialCardsView) -> BTreeSet<String> {
    view.cards
        .iter()
        .map(|card| card.component_name.clone())
        .collect()
}

fn first_document<T: DeserializeOwned>(output: &Output) -> T {
    output
        .stdout_json::<T>()
        .into_iter()
        .next()
        .expect("the command produced no JSON output")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("not a list")
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect()
}

fn uuid(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

fn contains(output: &Output, text: &str) -> bool {
    output.stdout_contains(text) || output.stderr_contains(text)
}

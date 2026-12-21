test_r::enable!();

use golem_rust::{
    actor_definition, agent_implementation, function_definition, tool_implementation,
};
use test_r::test;

#[actor_definition]
trait SynonymCounter: golem_rust::actor::BaseActor {
    fn new(seed: u32) -> Self;
    fn value(&self) -> u32;
}

struct SynonymCounterImpl(u32);

#[agent_implementation]
impl SynonymCounter for SynonymCounterImpl {
    fn new(seed: u32) -> Self {
        Self(seed)
    }
    fn value(&self) -> u32 {
        self.0
    }
}

#[function_definition]
trait SynonymEcho {
    fn echo(&self, value: String, caller: golem_rust::function::Principal) -> String;
}

struct SynonymEchoImpl;

#[golem_rust::universal_function_middleware(name = "synonym-audit")]
async fn synonym_audit(
    _name: String,
    _metadata: golem_rust::function::Function,
    _path: Vec<String>,
    _input: golem_rust::TypedSchemaValue,
    _stdin: Option<golem_rust::function::InputStream>,
    _stdout: Option<golem_rust::function::OutputStream>,
    _stderr: Option<golem_rust::function::OutputStream>,
    _principal: golem_rust::actor::Principal,
    _underlying: golem_rust::function::UnderlyingFunction,
) -> Result<
    golem_rust::function::InvocationResult,
    golem_rust::function::FunctionInvokeError<golem_rust::function::RawCustomFunctionError>,
> {
    Ok(golem_rust::function::InvocationResult {
        result: None,
        stdout: None,
        stderr: None,
    })
}

#[derive(golem_rust::ConfigSchema)]
struct SynonymConfig {
    value: String,
}

#[golem_rust::actor_client(type_name = "SynonymCounter")]
trait SynonymCaller {
    fn new(seed: u32, #[actor_config] config: golem_rust::actor::Config<SynonymConfig>) -> Self;
    fn value(&self) -> u32;
}

#[tool_implementation]
impl SynonymEcho for SynonymEchoImpl {
    fn echo(&self, value: String, _caller: golem_rust::actor::Principal) -> String {
        value
    }
}

#[derive(golem_rust::FunctionError)]
enum SynonymFailure {
    #[function_error(kind = "usage-error", exit_code = 2)]
    Invalid(String),
    #[tool_error(kind = "runtime-error", exit_code = 1)]
    Failed,
}

#[test]
fn synonyms_preserve_types_values_and_single_registration() {
    use golem_rust::actor::FunctionErrorSchema;
    use golem_rust::actor::{ActorTypeName, BaseActor};
    use golem_rust::agentic::{AgentTypeName, BaseAgent};
    let actor_name: ActorTypeName = AgentTypeName("SynonymCounter".into());
    assert!(golem_rust::actor::has_registered_actor_type(&actor_name));
    assert_eq!(
        golem_rust::actor::get_all_actor_types()
            .iter()
            .filter(|ty| ty.type_name == "SynonymCounter")
            .count(),
        1
    );
    assert!(golem_rust::actor::get_function_invoker_by_name("synonym-echo").is_some());
    assert!(golem_rust::function::get_function_middleware_by_name("synonym-audit").is_some());
    assert_eq!(
        golem_rust::actor::get_all_functions()
            .iter()
            .filter(|tool| tool.commands.nodes[0].name == "synonym-echo")
            .count(),
        1
    );
    let _: fn(&SynonymCounterImpl) -> String = <SynonymCounterImpl as BaseActor>::get_actor_id;
    let _: fn(&SynonymCounterImpl) -> String = <SynonymCounterImpl as BaseAgent>::get_agent_id;
    let _: fn(&SynonymCounterClient) -> String = SynonymCounterClient::get_actor_id;
    let _: fn(&SynonymCounterClient) -> String = SynonymCounterClient::get_agent_id;
    assert_eq!(
        std::any::TypeId::of::<golem_rust::ActorId>(),
        std::any::TypeId::of::<golem_rust::AgentId>()
    );
    assert_eq!(
        golem_rust::retry::Props::TARGET_ACTOR_TYPE,
        golem_rust::retry::Props::TARGET_AGENT_TYPE
    );
    let error: golem_rust::function::FunctionInvokeError<u32> =
        golem_rust::tool::ToolInvokeError::Tool(7);
    assert!(matches!(
        error.map_function(|value| value + 1),
        golem_rust::tool::ToolInvokeError::Tool(8)
    ));
    let _: Option<golem_rust::schema::function::Function> = None::<golem_rust::schema::tool::Tool>;
    let _: Option<golem_rust::actor::FunctionLiteral> = None::<golem_rust::actor::ToolLiteral>;
    let cases = SynonymFailure::error_cases().unwrap();
    assert_eq!(
        cases
            .iter()
            .map(|case| case.name.as_str())
            .collect::<Vec<_>>(),
        vec!["invalid", "failed"]
    );
    assert_eq!(
        SynonymFailure::Invalid("bad".into())
            .to_error_payload_value()
            .unwrap()
            .0,
        "invalid"
    );
    assert_eq!(
        SynonymFailure::Failed.to_error_payload_value().unwrap().0,
        "failed"
    );
    let _: fn(
        u32,
        Option<golem_rust::Uuid>,
    ) -> Result<golem_rust::ParsedActorId, golem_rust::GolemReflectError> =
        SynonymCallerClient::actor_id;
    let _: fn(
        u32,
        Option<golem_rust::Uuid>,
    ) -> Result<golem_rust::ParsedAgentId, golem_rust::GolemReflectError> =
        SynonymCallerClient::agent_id;
}

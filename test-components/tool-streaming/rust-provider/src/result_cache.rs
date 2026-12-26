use super::ToolRpc;
use golem_rust::{
    IntoSchema, IntoTypedSchemaValue, SchemaValue, ToolError, tool_definition, tool_implementation,
};

#[derive(Debug, Clone, ToolError)]
pub enum CacheProbeError {
    #[tool_error(kind = "runtime-error", exit_code = 7)]
    Failed { run: String },
}

/// Every result contains a random number, so two equal results are the result of one run.
#[tool_definition(version = "1.0.0")]
pub trait CacheProbe {
    /// The content of the owner's file `name`.
    #[command(annotations(read_only = true, ttl = "1h"))]
    async fn read(&self, name: String) -> String;

    #[command(annotations(read_only = true, ttl = "1s"))]
    async fn read_briefly(&self, name: String) -> String;

    #[command(annotations(read_only = true))]
    async fn read_without_ttl(&self, name: String) -> String;

    #[command(annotations(idempotent = true))]
    async fn read_idempotently(&self, name: String) -> String;

    #[command(annotations(read_only = true, ttl = "1h"))]
    async fn fail(&self, name: String) -> Result<String, CacheProbeError>;

    /// Declared as read-only, although it writes the file.
    #[command(annotations(read_only = true, ttl = "1h"))]
    async fn write_as_reader(&self, name: String) -> String;

    /// Calls `read` of this tool and adds its own random number to the result.
    #[command(annotations(read_only = true, ttl = "1h"))]
    async fn relay(&self, name: String) -> String;
}

struct CacheProbeImpl;

fn run_number() -> String {
    format!("{:016x}", wasi::random::random::get_random_u64())
}

fn observe(name: &str) -> String {
    let content = std::fs::read_to_string(format!("/{name}")).unwrap_or_else(|_| "missing".into());
    format!("{content}#{}", run_number())
}

#[derive(IntoSchema)]
struct ReadInput {
    name: String,
}

#[tool_implementation]
impl CacheProbe for CacheProbeImpl {
    async fn read(&self, name: String) -> String {
        observe(&name)
    }

    async fn read_briefly(&self, name: String) -> String {
        observe(&name)
    }

    async fn read_without_ttl(&self, name: String) -> String {
        observe(&name)
    }

    async fn read_idempotently(&self, name: String) -> String {
        observe(&name)
    }

    async fn fail(&self, _name: String) -> Result<String, CacheProbeError> {
        Err(CacheProbeError::Failed { run: run_number() })
    }

    async fn write_as_reader(&self, name: String) -> String {
        let run = run_number();
        std::fs::write(format!("/{name}"), &run).expect("the tool shares the owner's files");
        run
    }

    async fn relay(&self, name: String) -> String {
        let input = ReadInput { name }
            .into_typed_schema_value()
            .expect("the nested input has a schema");
        let result = ToolRpc::create("cache-probe")
            .expect("cache-probe is bound to the owner")
            .invoke_and_await(
                vec!["read".to_string()],
                golem_rust::encode_typed_schema_value(&input).expect("encode the nested input"),
                None,
                None,
                None,
            )
            .await
            .expect("the nested read succeeds");
        let value = golem_rust::decode_typed_schema_value_owned(
            result.result.expect("the nested read returns a value"),
        )
        .expect("decode the nested result");
        let SchemaValue::String(nested) = value.into_parts().1 else {
            panic!("the nested read returns a string");
        };
        format!("{}[{nested}]", run_number())
    }
}

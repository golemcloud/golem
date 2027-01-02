use super::*;
use golem_schema::tool::argv::{self, ParsedToolArguments};
use golem_schema::tool::*;
use golem_schema::{
    IntoSchema, IntoTypedSchemaValue, SchemaGraph, SchemaType, SchemaValue, try_into_schema_graph,
};

fn wire_value(value: SchemaValue) -> golem_rust::schema::wit::wire::SchemaValueTree {
    golem_rust::encode_schema_value(&value).unwrap()
}

#[test]
fn successful_results_preserve_output_and_validate_exit_status() {
    let status_type = try_into_schema_graph::<ProcessExitStatus>().unwrap();
    for status in [0, 7, 255] {
        let wire = || {
            Some(wire_value(
                ProcessExitStatus { exit_code: status }.to_value(),
            ))
        };
        let mut output = CommandOutput {
            stdout: b"payload".to_vec(),
            ..Default::default()
        };
        apply_result(&mut output, true, true, Some(&status_type), wire());
        assert_eq!(output.stdout, b"payload");
        assert_eq!(output.exit_code, status);
        assert!(output.stderr.is_empty());
        let mut output = CommandOutput::default();
        apply_result(&mut output, false, true, Some(&status_type), wire());
        assert_eq!(output.exit_code, status);
        assert!(output.stdout.is_empty());
        output.exit_code = 130;
        output.stderr = b"cancelled\n".to_vec();
        apply_result(&mut output, false, true, Some(&status_type), wire());
        assert_eq!(output.exit_code, 130);
        assert_eq!(output.stderr, b"cancelled\n");
    }
    let field = |name: &str, body| golem_schema::NamedFieldType {
        name: name.into(),
        body,
        metadata: Default::default(),
    };
    for (type_, value, expected) in [
        (SchemaType::s32(), SchemaValue::S32(7), "7\n"),
        (
            SchemaType::string(),
            SchemaValue::String("text".into()),
            "text",
        ),
        (SchemaType::bool(), SchemaValue::Bool(true), "true\n"),
        (
            SchemaType::record(vec![
                field("source", SchemaType::string()),
                field("hops", SchemaType::u32()),
            ]),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("Oslo".into()), SchemaValue::U32(2)],
            },
            "{\"hops\":2,\"source\":\"Oslo\"}\n",
        ),
    ] {
        let mut output = CommandOutput::default();
        apply_result(
            &mut output,
            false,
            false,
            Some(&SchemaGraph::anonymous(type_)),
            Some(wire_value(value)),
        );
        assert_eq!(output.stdout, expected.as_bytes());
        assert_eq!(output.exit_code, 0);
        assert!(output.stderr.is_empty());
    }
    let text_type = SchemaGraph::anonymous(SchemaType::string());
    let text = || Some(wire_value(SchemaValue::String("text".into())));
    let mut output = CommandOutput {
        stdout: b"stream".to_vec(),
        ..Default::default()
    };
    apply_result(&mut output, true, false, Some(&text_type), text());
    assert_eq!(output.stdout, b"stream");
    assert_eq!(output.exit_code, 0);
    apply_result(&mut output, true, true, Some(&status_type), text());
    assert_eq!(output.exit_code, 1);
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("expected ProcessExitStatus")
    );
    for (declared, value) in [(Some(&status_type), None), (None, text())] {
        let mut output = CommandOutput::default();
        apply_result(&mut output, true, true, declared, value);
        assert_eq!(output.exit_code, 1);
    }
    let mut wire = wire_value(ProcessExitStatus { exit_code: 0 }.to_value());
    wire.root = i32::MAX;
    let mut output = CommandOutput {
        stdout: b"partial".to_vec(),
        stderr: b"provider\n".to_vec(),
        ..Default::default()
    };
    apply_result(&mut output, true, true, Some(&status_type), Some(wire));
    assert_eq!(output.exit_code, 1);
    assert_eq!(output.stdout, b"partial");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("provider\nresult:"));
    assert!(stderr.len() > "provider\nresult:\n".len());
}

fn fixture() -> Tool {
    Tool {
        version: "1.0.0".into(),
        requires_filesystem: false,
        http_mount: None,
        schema: SchemaGraph::empty(),
        commands: CommandTree {
            nodes: vec![CommandNode {
                name: "fixture".into(),
                aliases: vec![],
                doc: Doc::default(),
                http: None,
                globals: Globals::default(),
                subcommands: vec![],
                body: Some(CommandBody {
                    prompt_hint: None,
                    positionals: Positionals {
                        fixed: vec![Positional {
                            name: "value".into(),
                            type_: SchemaType::string(),
                            doc: Doc::default(),
                            value_name: None,
                            default: None,
                            required: true,
                            accepts_stdio: false,
                        }],
                        ..Default::default()
                    },
                    options: vec![],
                    flags: vec![],
                    constraints: vec![],
                    stdin: None,
                    stdout: None,
                    stderr: None,
                    result: None,
                    errors: vec![],
                    annotations: None,
                }),
            }],
        },
    }
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn named_process_status_drives_shell_status_and_conditionals() {
    struct Invoker(Catalog);
    struct Prepared(Invocation);
    impl CommandInvoker for Invoker {
        fn prepare(
            &self,
            name: &str,
            args: &[String],
            variables: &HashMap<String, String>,
        ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
            self.0
                .prepare_invocation(name, args, variables)
                .map(|call| Box::new(Prepared(call)) as Box<dyn PreparedCommand>)
        }
    }
    impl PreparedCommand for Prepared {
        fn takes_stdin(&self) -> bool {
            false
        }
        fn invoke<'a>(
            &'a self,
            _: Option<Vec<u8>>,
            _: OutputWriter<'a>,
            _: OutputWriter<'a>,
        ) -> CommandFuture<'a> {
            Box::pin(async move {
                let SchemaValue::Record { fields } = self.0.input.value() else {
                    panic!()
                };
                let SchemaValue::String(status) = &fields[0] else {
                    panic!()
                };
                let wire = wire_value(
                    ProcessExitStatus {
                        exit_code: status.parse().unwrap(),
                    }
                    .to_value(),
                );
                let mut output = CommandOutput {
                    stdout: b"out\n".to_vec(),
                    ..Default::default()
                };
                apply_result(
                    &mut output,
                    self.0.stdout,
                    self.0.result_is_status,
                    self.0.result.as_deref(),
                    Some(wire),
                );
                Ok(output)
            })
        }
    }
    let mut tool = fixture();
    tool.schema = try_into_schema_graph::<ProcessExitStatus>().unwrap();
    let body = tool.commands.nodes[0].body.as_mut().unwrap();
    body.stdout = Some(StreamSpec {
        doc: Doc::default(),
        mime: vec![],
        required: false,
    });
    body.result = Some(ResultSpec {
        type_: tool.schema.root.clone(),
        doc: Doc::default(),
        formatters: vec![Formatter {
            name: "json".into(),
            doc: Doc::default(),
        }],
        default_formatter: "json".into(),
    });
    let catalog = Catalog::new(BTreeMap::from([("probe".into(), tool)])).unwrap();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let mut shell = bash_shell::session::Session::new().await.unwrap();
        shell.register_commands(vec![bash_shell::commands::CommandDescriptor {
            name: "probe".into(), help: String::new(),
        }], std::sync::Arc::new(Invoker(catalog))).unwrap();
        let output = shell.run("probe 7").await;
        assert_eq!(output.exit_code, 7);
        assert_eq!(output.stdout, b"out\n");
        assert!(output.stderr.is_empty());
        let output = shell.run("probe 7; echo $?; probe 7 && echo wrong || echo failed; probe 0 && echo passed || echo wrong").await;
        assert_eq!(output.stdout, b"out\n7\nout\nfailed\nout\npassed\n");
        assert_eq!(output.exit_code, 0);
        assert!(output.stderr.is_empty());
    });
}

#[test]
fn projection_uses_the_cli_parser_and_finishes_help_before_input() {
    let status_graph = try_into_schema_graph::<ProcessExitStatus>().unwrap();
    let anonymous = SchemaGraph::anonymous(status_graph.defs[0].body.clone());
    let mut lookalike = status_graph.clone();
    lookalike.defs[0].id = "example.Status".into();
    lookalike.root = SchemaType::ref_to("example.Status".into());
    for (graph, expected_status) in [
        (status_graph.clone(), true),
        (anonymous, false),
        (lookalike, false),
        (SchemaGraph::anonymous(SchemaType::s32()), false),
    ] {
        let mut tool = fixture();
        tool.commands.nodes[0].body.as_mut().unwrap().result = Some(ResultSpec {
            type_: graph.root.clone(),
            doc: Doc::default(),
            formatters: vec![Formatter {
                name: "json".into(),
                doc: Doc::default(),
            }],
            default_formatter: "json".into(),
        });
        tool.schema = graph;
        let catalog = Catalog::new(BTreeMap::from([("probe".into(), tool)])).unwrap();
        let call = catalog
            .prepare_invocation("probe", &["hello".into()], &HashMap::new())
            .unwrap_or_else(|output| panic!("{:?}", output.stderr));
        assert_eq!(call.result_is_status, expected_status);
    }
    let mut malformed = fixture();
    malformed.schema = status_graph;
    let SchemaType::Record { fields, .. } = &mut malformed.schema.defs[0].body else {
        panic!()
    };
    fields[0].body = SchemaType::s32();
    malformed.commands.nodes[0].body.as_mut().unwrap().result = Some(ResultSpec {
        type_: malformed.schema.root.clone(),
        doc: Doc::default(),
        formatters: vec![Formatter {
            name: "json".into(),
            doc: Doc::default(),
        }],
        default_formatter: "json".into(),
    });
    assert!(Catalog::new(BTreeMap::from([("probe".into(), malformed)])).is_err());
    let tool = fixture();
    let catalog = Catalog::new(BTreeMap::from([("renamed".into(), tool.clone())])).unwrap();
    let args = vec!["hello with spaces".into()];
    let ParsedToolArguments::Invoke {
        input: direct,
        command_path,
    } = argv::parse(&tool, &args).unwrap()
    else {
        panic!("expected invocation")
    };
    let prepared = catalog
        .prepare("renamed", &args, &HashMap::new())
        .unwrap_or_else(|output| panic!("{:?}", output.stderr));
    assert!(!prepared.takes_stdin());
    let projected = catalog
        .prepare_invocation("renamed", &args, &HashMap::new())
        .unwrap_or_else(|output| panic!("{:?}", output.stderr));
    assert_eq!(projected.input, *direct);
    assert_eq!(projected.path, command_path);
    assert_eq!(projected.name, "renamed");
    assert!(command_path.is_empty());
    assert_eq!(
        direct.value(),
        &golem_schema::SchemaValue::Record {
            fields: vec![golem_schema::SchemaValue::String(
                "hello with spaces".into()
            )],
        }
    );
    let expected_help = match argv::parse(&tool, &["--help".into()]).unwrap() {
        ParsedToolArguments::Help(text) => text,
        _ => panic!("expected help"),
    };
    let output = match catalog.prepare("renamed", &["--help".into()], &HashMap::new()) {
        Err(output) => output,
        Ok(_) => panic!("help must not invoke or consume input"),
    };
    assert_eq!(output.stdout, expected_help.as_bytes());
    assert_eq!(output.exit_code, 0);
    assert!(output.stderr.is_empty());
    for args in [vec![], vec!["--invalid".into()]] {
        let expected = argv::parse(&tool, &args).err().unwrap();
        let output = catalog
            .prepare("renamed", &args, &HashMap::new())
            .err()
            .unwrap();
        assert_eq!(output.stderr, format!("{expected}\n").as_bytes());
        assert_eq!(output.exit_code, 2);
    }
}

#[test]
fn a_bound_tool_that_declares_an_error_with_exit_code_zero_is_refused() {
    let zero = |name: &str| ErrorCase {
        name: name.into(),
        doc: Doc::default(),
        kind: ErrorKind::RuntimeError,
        exit_code: 0,
        payload: None,
    };
    let mut tool = fixture();
    tool.commands.nodes[0].body.as_mut().unwrap().errors = vec![zero("first"), zero("second")];
    let error = Catalog::new(BTreeMap::from([("exit-probe".into(), tool)]))
        .err()
        .expect("a declared error with exit code 0 refuses the catalog");
    let refusal = |case: &str| {
        format!(
            "error case \"{case}\" in command \"fixture\" has exit code 0, which means success; \
             a declared error needs an exit code from 1 to 255"
        )
    };
    assert_eq!(
        error,
        format!(
            "invalid tool \"exit-probe\": {}; {}",
            refusal("first"),
            refusal("second")
        )
    );
}

#[test]
fn tool_failures_map_to_shell_statuses_and_messages() {
    use golem_rust::schema::wit::wire::{AgentError, CustomToolError, RpcError, ToolError};
    let declared: BTreeMap<String, u8> = [("quota".to_string(), 42)].into();
    let custom = |name: &str| {
        let payload = golem_rust::encode_typed_schema_value(
            &golem_schema::try_into_typed_schema_value(&"over".to_string()).unwrap(),
        )
        .unwrap();
        RpcError::RemoteToolError(ToolError::CustomError(CustomToolError {
            name: name.into(),
            payload,
        }))
    };
    let cases = [
        (RpcError::Denied("no grant".into()), 3, "no grant"),
        (RpcError::NotFound("gone".into()), 127, "gone"),
        (
            RpcError::Cancelled("tool invocation was cancelled".into()),
            130,
            "tool invocation was cancelled",
        ),
        (
            RpcError::Cancelled("tool invocation cancelled".into()),
            130,
            "tool invocation cancelled",
        ),
        (
            RpcError::RemoteToolError(ToolError::Cancelled),
            130,
            "tool invocation was cancelled",
        ),
        (
            RpcError::RemoteAgentError(AgentError::Cancelled),
            130,
            "invocation was cancelled",
        ),
        (
            RpcError::RemoteToolError(ToolError::InvalidInput("bad".into())),
            2,
            "bad",
        ),
        (
            RpcError::RemoteToolError(ToolError::ConstraintViolation("too big".into())),
            2,
            "too big",
        ),
        (
            RpcError::RemoteToolError(ToolError::InvalidToolName("missing-tool".into())),
            1,
            "invalid tool name: missing-tool",
        ),
        (
            RpcError::RemoteToolError(ToolError::InvalidCommandPath(vec![
                "remote".into(),
                "add".into(),
            ])),
            1,
            "invalid command path: remote add",
        ),
        (
            RpcError::RemoteToolError(ToolError::InvalidResult("invalid output".into())),
            1,
            "invalid output",
        ),
        (RpcError::ProtocolError("broken".into()), 1, "broken"),
        (
            RpcError::RemoteInternalError("crashed".into()),
            1,
            "crashed",
        ),
        (RpcError::ResourceExhausted("limit".into()), 1, "limit"),
        (
            RpcError::Conflict("key already exists".into()),
            1,
            "key already exists",
        ),
        (
            RpcError::RemoteAgentError(AgentError::InvalidInput("agent input".into())),
            1,
            "agent input",
        ),
        (
            RpcError::RemoteAgentError(AgentError::InvalidMethod("agent method".into())),
            1,
            "agent method",
        ),
        (
            RpcError::RemoteAgentError(AgentError::InvalidType("agent type".into())),
            1,
            "agent type",
        ),
        (
            RpcError::RemoteAgentError(AgentError::InvalidAgentId("agent id".into())),
            1,
            "agent id",
        ),
        (
            RpcError::RemoteAgentError(AgentError::CustomError(
                golem_rust::encode_typed_schema_value(
                    &"private payload"
                        .to_string()
                        .into_typed_schema_value()
                        .unwrap(),
                )
                .unwrap(),
            )),
            1,
            "unexpected remote agent custom error",
        ),
        (custom("quota"), 42, "tool error: quota: \"over\""),
        // A name the tool did not declare still fails, with the generic status.
        (custom("surprise"), 1, "tool error: surprise: \"over\""),
    ];
    for (error, code, message) in cases {
        assert_eq!(rpc_failure(error, &declared), (code, message.to_string()));
    }

    let mut payload = golem_rust::encode_typed_schema_value(
        &"private payload"
            .to_string()
            .into_typed_schema_value()
            .unwrap(),
    )
    .unwrap();
    payload.value.root = i32::MAX;
    let error = RpcError::RemoteToolError(ToolError::CustomError(CustomToolError {
        name: "quota".into(),
        payload,
    }));
    assert_eq!(
        rpc_failure(error, &declared),
        (42, "tool error: quota".into()),
    );
}

#[test]
fn a_bound_command_is_named_by_its_tool_and_subcommands() {
    let path = |parts: &[&str]| {
        parts
            .iter()
            .map(|part| part.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        command_label("crash-out", &path(&["emit-then-panic"])),
        "crash-out emit-then-panic"
    );
    assert_eq!(
        command_label("git", &path(&["remote", "add"])),
        "git remote add"
    );
    // A tool whose root command has the body has no subcommand path.
    assert_eq!(command_label("fixture", &[]), "fixture");
}

#[test]
fn a_failed_output_channel_is_a_plain_line_that_names_the_command() {
    let cases = [
        (
            ByteStreamFailure::Cancelled,
            "stdout",
            "crash-out emit-then-panic: stdout: cancelled",
        ),
        (
            ByteStreamFailure::Abandoned,
            "stderr",
            "crash-out emit-then-panic: stderr: abandoned",
        ),
        (
            ByteStreamFailure::ResourceExhausted,
            "stdout",
            "crash-out emit-then-panic: stdout: resource exhausted",
        ),
        (
            ByteStreamFailure::Failed("stream producer failed".into()),
            "stdout",
            "crash-out emit-then-panic: stdout: failed: stream producer failed",
        ),
    ];
    for (failure, channel, line) in cases {
        assert_eq!(
            output_failure_line("crash-out emit-then-panic", channel, &failure, None),
            line
        );
    }
}

#[test]
fn a_crash_text_that_the_call_error_repeats_is_written_once() {
    let trace = "error while executing at wasm backtrace:\n    0:  0x3ae41 - provider.wasm!abort: \
                 wasm trap: wasm `unreachable` instruction executed";
    let failure = ByteStreamFailure::Failed(trace.into());
    // A crashed tool's streams and its call error carry the same text; the error follows.
    assert_eq!(
        output_failure_line("crash-out emit-then-panic", "stdout", &failure, Some(trace)),
        "crash-out emit-then-panic: stdout: failed"
    );
    // A different call error does not hide the stream's own text.
    assert_eq!(
        output_failure_line(
            "crash-out emit-then-panic",
            "stdout",
            &failure,
            Some("tool error: other")
        ),
        format!("crash-out emit-then-panic: stdout: failed: {trace}")
    );
}

#[test]
fn a_failed_stdin_write_is_a_plain_line_that_names_the_command() {
    let cases = [
        (
            StreamWriteError::Closed(ByteStreamCloseCause::ConsumerCancelled),
            "fixture transfer: stdin: closed by the tool",
        ),
        (
            StreamWriteError::Closed(ByteStreamCloseCause::Finished),
            "fixture transfer: stdin: closed",
        ),
        (
            StreamWriteError::Closed(ByteStreamCloseCause::Failed(
                ByteStreamFailure::ResourceExhausted,
            )),
            "fixture transfer: stdin: resource exhausted",
        ),
        (
            StreamWriteError::ConcurrentOperation,
            "fixture transfer: stdin: concurrent write",
        ),
    ];
    for (error, line) in cases {
        assert_eq!(stdin_failure_line("fixture transfer", &error), line);
    }
}

fn option(name: &str, shape: OptionShape, default: Option<SchemaValue>) -> OptionSpec {
    OptionSpec {
        long: name.into(),
        short: None,
        aliases: vec![],
        doc: Doc::default(),
        value_name: None,
        shape,
        default,
        required: false,
        env_var: None,
    }
}

/// A tool with one command, `run`, that takes `options`.
fn tool_with(options: Vec<OptionSpec>) -> Tool {
    let mut tool = fixture();
    let mut run = tool.commands.nodes[0].clone();
    run.name = "run".into();
    let body = run.body.as_mut().unwrap();
    body.positionals = Positionals::default();
    body.options = options;
    tool.commands.nodes[0].body = None;
    tool.commands.nodes[0].subcommands = vec![CommandIndex(1)];
    tool.commands.nodes.push(run);
    tool
}

fn string(value: &str) -> SchemaValue {
    SchemaValue::String(value.into())
}

/// The input record that `tool run ARGS` gives when the shell has `variables`.
fn record(tool: Tool, args: &[&str], variables: &[(&str, &str)]) -> Vec<SchemaValue> {
    let catalog = Catalog::new(BTreeMap::from([("tool".into(), tool)])).unwrap();
    let args: Vec<String> = ["run"].iter().chain(args).map(|s| s.to_string()).collect();
    let variables: HashMap<String, String> = variables
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    let invocation = catalog
        .prepare_invocation("tool", &args, &variables)
        .unwrap_or_else(|output| panic!("{}", String::from_utf8_lossy(&output.stderr)));
    match invocation.input.value() {
        SchemaValue::Record { fields } => fields.clone(),
        other => panic!("not a record: {other:?}"),
    }
}

#[test]
fn a_declared_variable_reaches_the_input_record() {
    let tool = || {
        let mut region = option(
            "region",
            OptionShape::Scalar(SchemaType::string()),
            Some(string("local")),
        );
        region.env_var = Some("REGION".into());
        tool_with(vec![region])
    };
    assert_eq!(record(tool(), &[], &[]), vec![string("local")]);
    assert_eq!(record(tool(), &[], &[("REGION", "eu")]), vec![string("eu")]);
    assert_eq!(
        record(tool(), &["--region", "us"], &[("REGION", "eu")]),
        vec![string("us")]
    );
}

#[test]
fn an_option_gets_the_shell_directory_only_when_it_declares_the_variable() {
    // The shape of `npm`, `node` and `tsc`: a plain `--cwd` with a default and no declaration.
    let plain = || {
        tool_with(vec![option(
            "cwd",
            OptionShape::Scalar(SchemaType::string()),
            Some(string("/workspace")),
        )])
    };
    assert_eq!(
        record(plain(), &[], &[("PWD", "/work/app")]),
        vec![string("/workspace")]
    );
    assert_eq!(
        record(plain(), &["--cwd", "/x"], &[("PWD", "/work/app")]),
        vec![string("/x")]
    );
    // The shape of `git`: an inherited global `--cwd` that declares `PWD`.
    let declared = || {
        let mut cwd = option(
            "cwd",
            OptionShape::Scalar(SchemaType::string()),
            Some(string("/")),
        );
        cwd.env_var = Some("PWD".into());
        let mut tool = tool_with(vec![]);
        tool.commands.nodes[0].globals.options = vec![cwd];
        tool
    };
    assert_eq!(record(declared(), &[], &[]), vec![string("/")]);
    assert_eq!(
        record(declared(), &[], &[("PWD", "/work/repo")]),
        vec![string("/work/repo")]
    );
}

/// The stdout of `script` in a new shell that binds `tools`. Instead of a call, each bound tool
/// writes the string fields of its input record to stdout, one per line.
#[cfg(not(target_arch = "wasm32"))]
fn input_records(tools: Vec<(&str, Tool)>, script: &str) -> String {
    struct Invoker(Catalog);
    struct Prepared(Invocation);
    impl CommandInvoker for Invoker {
        fn prepare(
            &self,
            name: &str,
            args: &[String],
            variables: &HashMap<String, String>,
        ) -> Result<Box<dyn PreparedCommand>, CommandOutput> {
            self.0
                .prepare_invocation(name, args, variables)
                .map(|call| Box::new(Prepared(call)) as Box<dyn PreparedCommand>)
        }
    }
    impl PreparedCommand for Prepared {
        fn takes_stdin(&self) -> bool {
            false
        }
        fn invoke<'a>(
            &'a self,
            _: Option<Vec<u8>>,
            _: OutputWriter<'a>,
            _: OutputWriter<'a>,
        ) -> CommandFuture<'a> {
            Box::pin(async move {
                let SchemaValue::Record { fields } = self.0.input.value() else {
                    panic!("not a record")
                };
                let stdout = fields
                    .iter()
                    .map(|field| match field {
                        SchemaValue::String(text) => format!("{text}\n"),
                        other => panic!("not a string: {other:?}"),
                    })
                    .collect::<String>();
                Ok(CommandOutput {
                    stdout: stdout.into_bytes(),
                    ..Default::default()
                })
            })
        }
    }
    let descriptors = tools
        .iter()
        .map(|(name, _)| bash_shell::commands::CommandDescriptor {
            name: name.to_string(),
            help: String::new(),
        })
        .collect();
    let tools = tools
        .into_iter()
        .map(|(name, tool)| (name.to_string(), tool))
        .collect();
    let invoker = Invoker(Catalog::new(tools).unwrap());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut shell = bash_shell::session::Session::new().await.unwrap();
            shell
                .register_commands(descriptors, std::sync::Arc::new(invoker))
                .unwrap();
            let output = shell.run(script).await;
            assert!(
                output.exit_code == 0 && output.stderr.is_empty(),
                "{script}: {output:?}"
            );
            String::from_utf8(output.stdout).unwrap()
        })
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn after_cd_a_tool_option_that_declares_pwd_gets_the_new_directory() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    std::fs::create_dir(parent.join("repo")).unwrap();
    let repo = parent.join("repo").display().to_string();
    let parent = parent.display().to_string();
    // The shape of `git`: a `--cwd` that declares `PWD`, beside a `--root` that declares nothing.
    let mut cwd = option(
        "cwd",
        OptionShape::Scalar(SchemaType::string()),
        Some(string("/")),
    );
    cwd.env_var = Some("PWD".into());
    let root = option(
        "root",
        OptionShape::Scalar(SchemaType::string()),
        Some(string("/workspace")),
    );
    let tool = tool_with(vec![cwd, root]);
    for (line, expected) in [
        ("tool run", format!("{repo}\n/workspace\n")),
        // The directory, not what the script assigned to the variable.
        ("PWD=/wrong; tool run", format!("{repo}\n/workspace\n")),
        ("tool run --cwd /x", "/x\n/workspace\n".to_string()),
    ] {
        let script = format!("cd '{parent}'; cd repo; {line}");
        assert_eq!(
            input_records(vec![("tool", tool.clone())], &script),
            expected,
            "{script}"
        );
    }
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn an_exported_variable_does_not_reach_a_tool_that_declares_nothing() {
    // `--secret-x` has the name of the variable, but declares no variable.
    let plain = tool_with(vec![option(
        "secret-x",
        OptionShape::Scalar(SchemaType::string()),
        Some(string("unset")),
    )]);
    let mut secret = option(
        "secret",
        OptionShape::Scalar(SchemaType::string()),
        Some(string("unset")),
    );
    secret.env_var = Some("SECRET_X".into());
    let declared = tool_with(vec![secret]);
    for (script, expected) in [
        ("export SECRET_X=leaked; plain run", "unset\n"),
        // A tool that declares the variable gets it from the same shell, but only when exported.
        ("export SECRET_X=shown; declared run", "shown\n"),
        ("SECRET_X=hidden; declared run", "unset\n"),
    ] {
        let tools = vec![("plain", plain.clone()), ("declared", declared.clone())];
        assert_eq!(input_records(tools, script), expected, "{script}");
    }
}

#[test]
fn a_bound_tool_with_a_verbatim_dash_dash_tail_takes_it_without_the_separator() {
    // The shape of `node`, `npm`, `npx` and `tsc`, under a name the shell does not know.
    let mut tool = fixture();
    tool.commands.nodes[0].name = "compile".into();
    let body = tool.commands.nodes[0].body.as_mut().unwrap();
    body.options = vec![option(
        "cwd",
        OptionShape::Scalar(SchemaType::string()),
        Some(string("/workspace")),
    )];
    body.positionals = Positionals {
        fixed: vec![],
        tail: Some(TailPositional {
            name: "args".into(),
            doc: Doc::default(),
            value_name: None,
            item_type: SchemaType::string(),
            min: 0,
            max: None,
            separator: Some("--".into()),
            verbatim: true,
            accepts_stdio: false,
        }),
    };
    let catalog = Catalog::new(BTreeMap::from([("compile".into(), tool.clone())])).unwrap();
    let list = |items: &[&str]| SchemaValue::List {
        elements: items.iter().map(|item| string(item)).collect(),
    };
    for (args, tail, cwd) in [
        (vec!["fib.ts"], vec!["fib.ts"], "/workspace"),
        (
            vec!["--noEmit", "fib.ts"],
            vec!["--noEmit", "fib.ts"],
            "/workspace",
        ),
        (
            vec!["--cwd", "/workspace/project", "fib.ts", "--cwd", "x"],
            vec!["fib.ts", "--cwd", "x"],
            "/workspace/project",
        ),
        (vec!["--", "--cwd", "x"], vec!["--cwd", "x"], "/workspace"),
    ] {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let ParsedToolArguments::Invoke { input, .. } = argv::parse(&tool, &args).unwrap() else {
            panic!("expected invocation")
        };
        let invocation = catalog
            .prepare_invocation("compile", &args, &HashMap::new())
            .unwrap_or_else(|output| panic!("{}", String::from_utf8_lossy(&output.stderr)));
        assert_eq!(invocation.input, *input, "{args:?}");
        assert_eq!(
            invocation.input.value(),
            &SchemaValue::Record {
                fields: vec![list(&tail), string(cwd)],
            },
            "{args:?}"
        );
    }
    let help = match catalog.prepare("compile", &["--help".into()], &HashMap::new()) {
        Err(output) => String::from_utf8(output.stdout).unwrap(),
        Ok(_) => panic!("help must not invoke"),
    };
    // The shape of `python`: the same tail, with a `--cwd` that declares `PWD`.
    let mut tool = tool;
    tool.commands.nodes[0].body.as_mut().unwrap().options[0].env_var = Some("PWD".into());
    let catalog = Catalog::new(BTreeMap::from([("compile".into(), tool.clone())])).unwrap();
    let variables = HashMap::from([("PWD".to_string(), "/work/app".to_string())]);
    for (args, tail, cwd) in [
        (vec!["fib.ts"], vec!["fib.ts"], "/work/app"),
        (
            vec!["fib.ts", "--cwd", "/x"],
            vec!["fib.ts", "--cwd", "/x"],
            "/work/app",
        ),
        (vec!["--cwd", "/x", "fib.ts"], vec!["fib.ts"], "/x"),
    ] {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let ParsedToolArguments::Invoke { input, .. } =
            argv::parse_with_variables(&tool, &args, &variables).unwrap()
        else {
            panic!("expected invocation")
        };
        let invocation = catalog
            .prepare_invocation("compile", &args, &variables)
            .unwrap_or_else(|output| panic!("{}", String::from_utf8_lossy(&output.stderr)));
        assert_eq!(invocation.input, *input, "{args:?}");
        assert_eq!(
            invocation.input.value(),
            &SchemaValue::Record {
                fields: vec![list(&tail), string(cwd)],
            },
            "{args:?}"
        );
    }
    assert!(
        help.starts_with("Usage: compile [OPTIONS] [--] [args]..."),
        "{help}"
    );
}

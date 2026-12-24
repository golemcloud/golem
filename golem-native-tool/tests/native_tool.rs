use golem_native_tool::{
    Caller, HostResult, IntoTypedSchemaValue, NativeToolCancellation, NativeToolInvocation,
    NativeToolInvoker, NativeToolOutput, NativeToolOutputHandle, NativeToolRpcError,
    NativeToolStdin, NativeToolStdinHandle, SchemaValue, ToolError, TypedSchemaValue,
    tool_definition, tool_implementation,
};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use test_r::test;

test_r::enable!();

macro_rules! native_stream_fixture {
    ($module:ident, $definition:ident, $implementation:ident, $cancellation:ident, $stdin:ident, $output:ident) => {
        mod $module {
            use super::*;

            #[golem_native_tool::$definition]
            trait NativeStreams<Ctx: Send> {
                #[arg(stderr, channel = "stderr")]
                async fn required(
                    &self,
                    context: &mut Ctx,
                    cancellation: golem_native_tool::$cancellation,
                    stdin: golem_native_tool::$stdin<Ctx>,
                    stdout: golem_native_tool::$output<Ctx>,
                    stderr: golem_native_tool::$output<Ctx>,
                ) -> bool;

                #[arg(stderr, channel = "stderr")]
                fn optional(
                    &self,
                    context: &mut Ctx,
                    stdin: Option<golem_native_tool::$stdin<Ctx>>,
                    stdout: Option<golem_native_tool::$output<Ctx>>,
                    stderr: Option<golem_native_tool::$output<Ctx>>,
                ) -> bool;

                fn native_function_invoker(&self, context: &mut Ctx, value: String) -> String;
            }

            pub struct Implementation;

            #[golem_native_tool::$implementation]
            impl NativeStreams<Vec<String>> for Implementation {
                async fn required(
                    &self,
                    context: &mut Vec<String>,
                    cancellation: NativeToolCancellation,
                    mut stdin: NativeToolStdin<Vec<String>>,
                    mut stdout: NativeToolOutput<Vec<String>>,
                    mut stderr: NativeToolOutput<Vec<String>>,
                ) -> bool {
                    let bytes = stdin.read(context).await.unwrap().unwrap();
                    stdout.write(context, bytes).await.unwrap();
                    stderr.write(context, b"diagnostic".to_vec()).await.unwrap();
                    stdout.finish(context).await.unwrap();
                    stderr.finish(context).await.unwrap();
                    cancellation.is_cancelled().await
                }

                fn optional(
                    &self,
                    _context: &mut Vec<String>,
                    stdin: Option<NativeToolStdin<Vec<String>>>,
                    stdout: Option<NativeToolOutput<Vec<String>>>,
                    stderr: Option<NativeToolOutput<Vec<String>>>,
                ) -> bool {
                    stdin.is_some() && stdout.is_some() && stderr.is_some()
                }

                fn native_function_invoker(
                    &self,
                    _context: &mut Vec<String>,
                    value: String,
                ) -> String {
                    value
                }
            }

            pub fn call_user_handler() -> String {
                Implementation.native_function_invoker(&mut vec![], "user handler".into())
            }
        }
    };
}

native_stream_fixture!(
    original_streams,
    tool_definition,
    tool_implementation,
    NativeToolCancellation,
    NativeToolStdin,
    NativeToolOutput
);
native_stream_fixture!(
    function_streams,
    function_definition,
    function_implementation,
    NativeFunctionCancellation,
    NativeFunctionStdin,
    NativeFunctionOutput
);

mod tool_spelling_with_inherent_function_invoker {
    use super::*;

    #[tool_definition]
    trait Search<Ctx: Send> {
        fn find(&self, context: &mut Ctx, query: String) -> String;
    }

    pub struct Implementation;

    impl Implementation {
        pub fn native_function_invoker(&self) -> &'static str {
            "user method"
        }
    }

    #[tool_implementation]
    impl Search<()> for Implementation {
        fn find(&self, _context: &mut (), query: String) -> String {
            query
        }
    }
}

#[test]
fn tool_spelling_leaves_inherent_function_invoker_to_the_user() {
    use tool_spelling_with_inherent_function_invoker::Implementation;
    assert_eq!(Implementation.native_function_invoker(), "user method");
    let metadata = Implementation.native_tool_invoker().metadata();
    assert!(metadata.command_index_by_path(&["find".into()]).is_some());
}

#[test]
async fn native_function_handles_preserve_metadata_injection_and_user_methods() {
    assert_eq!(original_streams::call_user_handler(), "user handler");
    assert_eq!(function_streams::call_user_handler(), "user handler");
    let original = original_streams::Implementation.native_tool_invoker();
    let function = function_streams::Implementation.native_function_invoker_1();
    let metadata = function.metadata();
    assert_eq!(metadata, original.metadata());
    for (command, required) in [("required", true), ("optional", false)] {
        let index = metadata.command_index_by_path(&[command.into()]).unwrap();
        let body = metadata.commands.nodes[index].body.as_ref().unwrap();
        assert_eq!(body.stdin.as_ref().unwrap().required, required);
        assert_eq!(body.stdout.as_ref().unwrap().required, required);
        assert_eq!(body.stderr.as_ref().unwrap().required, required);
        assert!(
            metadata
                .canonical_input_model(index)
                .unwrap()
                .fields
                .is_empty()
        );
    }
    for present in [false, true] {
        let mut context = vec![];
        let mut input = invocation(&metadata, "optional", vec![]);
        if present {
            input.stdin = Some(Box::new(Input(Some(b"hello".to_vec()))));
            input.stdout = Some(Box::new(Output));
            input.stderr = Some(Box::new(Output));
        }
        let result = function.invoke(&mut context, input).await.unwrap().unwrap();
        assert_eq!(result.result.unwrap().value(), &SchemaValue::Bool(present));
    }
    let mut context = vec![];
    let mut input = invocation(&metadata, "required", vec![]);
    input.cancellation = NativeToolCancellation::from_observer(std::sync::Arc::new(Cancelled));
    input.stdin = Some(Box::new(Input(Some(b"hello".to_vec()))));
    input.stdout = Some(Box::new(Output));
    input.stderr = Some(Box::new(Output));
    let result = function.invoke(&mut context, input).await.unwrap().unwrap();
    assert_eq!(result.result.unwrap().value(), &SchemaValue::Bool(true));
    assert_eq!(
        context,
        [
            "read",
            "write:hello",
            "write:diagnostic",
            "finish",
            "finish"
        ]
    );
    let missing = function
        .invoke(&mut context, invocation(&metadata, "required", vec![]))
        .await
        .unwrap();
    assert!(matches!(missing, Err(NativeToolRpcError::InvalidInput(_))));
}

#[tool_definition(version = "1.2.3")]
trait Counter {
    /// Adds a value to the host-owned counter.
    async fn counter(&self, context: &mut u64, value: u64) -> u64;
}

struct CounterImpl;

#[tool_implementation]
impl Counter for CounterImpl {
    async fn counter(&self, context: &mut u64, value: u64) -> u64 {
        *context += value;
        *context
    }
}

#[test]
async fn metadata_and_send_invocation_share_sdk_authoring() {
    let invoker = CounterImpl.native_tool_invoker();
    let metadata = invoker.metadata();
    let definition = invoker.definition("counter", "7").unwrap();
    assert_eq!(definition.tool, metadata);
    assert_eq!(definition.id, "counter");
    assert_eq!(definition.implementation_version, "7");
    definition.validate().unwrap();
    let mut mismatched = definition.clone();
    mismatched.metadata_digest[0] ^= 1;
    assert!(mismatched.validate().is_err());
    assert_eq!(metadata.version, "1.2.3");
    assert_eq!(metadata.commands.nodes[0].name, "counter");
    assert_eq!(
        metadata.commands.nodes[0].doc.summary,
        "Adds a value to the host-owned counter."
    );

    let model = metadata.canonical_input_model(0).unwrap();
    let input = TypedSchemaValue::new(
        model.record_schema,
        SchemaValue::Record {
            fields: vec![SchemaValue::U64(4)],
        },
    );
    let mut state = 3u64;
    let result = invoker
        .invoke(
            &mut state,
            NativeToolInvocation {
                command_path: vec![],
                input,
                caller: Caller::anonymous(),
                cancellation: NativeToolCancellation::unavailable(),
                stdin: None,
                stdout: None,
                stderr: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.result.unwrap().value(), &SchemaValue::U64(7));
}

#[derive(Debug, ToolError)]
enum DeclaredError {
    #[tool_error(kind = "usage-error", exit_code = 2)]
    Rejected,
    #[tool_error(kind = "runtime-error", exit_code = 1)]
    Cancelled,
}

impl golem_native_tool::IsCancelled for DeclaredError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

#[tool_definition]
trait FallibleNative {
    fn unit(&self, context: &mut FallibleContext, fail: bool) -> HostResult<()>;
    fn cancelled(&self, context: &mut FallibleContext) -> Result<(), DeclaredError>;
    fn separated(
        &self,
        context: &mut FallibleContext,
        infrastructure_failure: bool,
        declared_failure: bool,
    ) -> HostResult<Result<u64, DeclaredError>>;
}

struct FallibleNativeImpl;

#[derive(Default)]
struct FallibleContext {
    called: bool,
}

impl FallibleContext {
    fn host_function(&mut self, fail: bool) -> HostResult<()> {
        self.called = true;
        if fail {
            anyhow::bail!("host function failed")
        }
        Ok(())
    }
}

#[tool_implementation]
impl FallibleNative for FallibleNativeImpl {
    fn unit(&self, context: &mut FallibleContext, fail: bool) -> HostResult<()> {
        context.host_function(fail)?;
        Ok(())
    }

    fn cancelled(&self, _context: &mut FallibleContext) -> Result<(), DeclaredError> {
        Err(DeclaredError::Cancelled)
    }

    fn separated(
        &self,
        context: &mut FallibleContext,
        infrastructure_failure: bool,
        declared_failure: bool,
    ) -> HostResult<Result<u64, DeclaredError>> {
        context.called = true;
        if infrastructure_failure {
            anyhow::bail!("infrastructure failure")
        } else if declared_failure {
            Ok(Err(DeclaredError::Rejected))
        } else {
            Ok(Ok(42))
        }
    }
}

fn invocation<Ctx>(
    metadata: &golem_native_tool::Tool,
    command: &str,
    fields: Vec<SchemaValue>,
) -> NativeToolInvocation<Ctx> {
    let index = metadata
        .command_index_by_path(&[command.to_string()])
        .unwrap();
    let model = metadata.canonical_input_model(index).unwrap();
    NativeToolInvocation {
        command_path: vec![command.to_string()],
        input: TypedSchemaValue::new(model.record_schema, SchemaValue::Record { fields }),
        caller: Caller::anonymous(),
        cancellation: NativeToolCancellation::unavailable(),
        stdin: None,
        stdout: None,
        stderr: None,
    }
}

#[test]
async fn host_result_unit_has_a_distinct_infrastructure_channel() {
    let invoker = FallibleNativeImpl.native_tool_invoker();
    let metadata = invoker.metadata();
    let mut context = FallibleContext::default();
    assert!(
        invoker
            .invoke(
                &mut context,
                invocation(&metadata, "unit", vec![SchemaValue::Bool(false)])
            )
            .await
            .unwrap()
            .unwrap()
            .result
            .is_none()
    );
    assert!(context.called);

    let error = invoker
        .invoke(
            &mut context,
            invocation(&metadata, "unit", vec![SchemaValue::Bool(true)]),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "host function failed");
}

#[test]
async fn host_result_keeps_declared_tool_errors_separate() {
    let invoker = FallibleNativeImpl.native_tool_invoker();
    let metadata = invoker.metadata();
    let mut context = FallibleContext::default();
    assert_eq!(
        invoker
            .invoke(&mut context, invocation(&metadata, "cancelled", vec![]))
            .await
            .unwrap(),
        Err(NativeToolRpcError::Cancelled)
    );
    let declared = invoker
        .invoke(
            &mut context,
            invocation(
                &metadata,
                "separated",
                vec![SchemaValue::Bool(false), SchemaValue::Bool(true)],
            ),
        )
        .await
        .unwrap();
    let Err(NativeToolRpcError::Custom { name, payload }) = declared else {
        panic!("expected declared tool error")
    };
    assert_eq!(name, "rejected");
    assert_eq!(
        payload.value(),
        &SchemaValue::Tuple {
            elements: Vec::new()
        }
    );

    let infrastructure = invoker
        .invoke(
            &mut context,
            invocation(
                &metadata,
                "separated",
                vec![SchemaValue::Bool(true), SchemaValue::Bool(false)],
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(infrastructure.to_string(), "infrastructure failure");

    let success = invoker
        .invoke(
            &mut context,
            invocation(
                &metadata,
                "separated",
                vec![SchemaValue::Bool(false), SchemaValue::Bool(false)],
            ),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(success.result.unwrap().value(), &SchemaValue::U64(42));
}

#[tool_definition]
trait NativeChild<Ctx: Send + Extend<String>> {
    async fn run(
        &self,
        context: &mut Ctx,
        verbose: bool,
        name: String,
        caller: golem_native_tool::Caller,
        cancellation: NativeToolCancellation,
        stdin: NativeToolStdin<Ctx>,
        stdout: Option<NativeToolOutput<Ctx>>,
    ) -> String;
}

struct NativeChildImpl<Ctx>(PhantomData<fn(Ctx)>);

#[tool_implementation]
impl<Ctx> NativeChild<Ctx> for NativeChildImpl<Ctx>
where
    Ctx: Send + Extend<String> + 'static,
{
    async fn run(
        &self,
        context: &mut Ctx,
        verbose: bool,
        name: String,
        caller: Caller,
        cancellation: NativeToolCancellation,
        mut stdin: NativeToolStdin<Ctx>,
        mut stdout: Option<NativeToolOutput<Ctx>>,
    ) -> String {
        let bytes = stdin.read(context).await.unwrap().unwrap();
        if let Some(stdout) = &mut stdout {
            stdout.write(context, bytes).await.unwrap();
            stdout.finish(context).await.unwrap();
        }
        context.extend([name.clone()]);
        format!(
            "{verbose}:{name}:{caller:?}:{}",
            cancellation.is_cancelled().await
        )
    }
}

#[tool_definition]
trait NativeParent<Ctx: Send + Extend<String> + 'static> {
    #[arg(verbose = "global", aliases = ["chatty"], kind = "flag")]
    #[command(name = "child", aliases = ["c"], subtree = NativeChild::<Ctx>)]
    async fn child(
        &self,
        context: &mut Ctx,
        verbose: bool,
        cancellation: NativeToolCancellation,
    ) -> NativeChildImpl<Ctx>;
}

struct NativeParentImpl<Ctx>(PhantomData<fn(Ctx)>);

#[tool_implementation]
impl<Ctx: Send + Extend<String> + 'static> NativeParent<Ctx> for NativeParentImpl<Ctx> {
    async fn child(
        &self,
        context: &mut Ctx,
        _verbose: bool,
        cancellation: NativeToolCancellation,
    ) -> NativeChildImpl<Ctx> {
        context.extend([format!("factory:{}", cancellation.is_cancelled().await)]);
        NativeChildImpl(PhantomData)
    }
}

struct Cancelled;

impl golem_native_tool::NativeToolCancellationObserver for Cancelled {
    fn is_cancelled(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { true })
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

struct Input(Option<Vec<u8>>);
impl NativeToolStdinHandle<Vec<String>> for Input {
    fn read<'a>(
        &'a mut self,
        context: &'a mut Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Option<Result<Vec<u8>, String>>> + Send + 'a>> {
        Box::pin(async move {
            context.push("read".into());
            self.0.take().map(Ok)
        })
    }
}

struct Output;
impl NativeToolOutputHandle<Vec<String>> for Output {
    fn write<'a>(
        &'a mut self,
        context: &'a mut Vec<String>,
        bytes: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            context.push(format!("write:{}", String::from_utf8(bytes).unwrap()));
            Ok(())
        })
    }
    fn finish<'a>(
        &'a mut self,
        context: &'a mut Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            context.push("finish".into());
            Ok(())
        })
    }
}

struct RecordingOutput {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl NativeToolOutputHandle<()> for RecordingOutput {
    fn write<'a>(
        &'a mut self,
        _context: &'a mut (),
        bytes: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        self.bytes.lock().unwrap().extend(bytes);
        Box::pin(async { Ok(()) })
    }

    fn finish<'a>(
        &'a mut self,
        _context: &'a mut (),
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

struct DualOutputInvoker;

impl NativeToolInvoker<()> for DualOutputInvoker {
    fn metadata(&self) -> golem_native_tool::Tool {
        CounterImpl.native_tool_invoker().metadata()
    }

    fn invoke<'a>(
        &'a self,
        context: &'a mut (),
        mut invocation: NativeToolInvocation<()>,
    ) -> golem_native_tool::NativeToolFuture<'a, std::convert::Infallible> {
        Box::pin(async move {
            let mut stdout = invocation.stdout.take().expect("stdout requested");
            let mut stderr = invocation.stderr.take().expect("stderr requested");
            stdout.write(context, vec![0, 1, 2]).await.unwrap();
            stderr.write(context, vec![9, 8]).await.unwrap();
            stdout.finish(context).await.unwrap();
            stderr.finish(context).await.unwrap();
            Ok(Ok(golem_native_tool::NativeToolStructuredResult {
                result: None,
            }))
        })
    }
}

#[test]
async fn native_invocation_delivers_distinct_stdout_and_stderr_handles() {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let invocation = NativeToolInvocation {
        command_path: Vec::new(),
        input: ().into_typed_schema_value().unwrap(),
        caller: Caller::anonymous(),
        cancellation: NativeToolCancellation::unavailable(),
        stdin: None,
        stdout: Some(Box::new(RecordingOutput {
            bytes: stdout.clone(),
        })),
        stderr: Some(Box::new(RecordingOutput {
            bytes: stderr.clone(),
        })),
    };

    DualOutputInvoker
        .invoke(&mut (), invocation)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(*stdout.lock().unwrap(), [0, 1, 2]);
    assert_eq!(*stderr.lock().unwrap(), [9, 8]);
}

#[test]
async fn subtree_routes_to_explicit_child_instance_with_inherited_globals_aliases_and_streams() {
    let invoker = NativeParentImpl::<Vec<String>>(PhantomData).native_tool_invoker();
    let metadata = invoker.metadata();
    let child = metadata
        .command_index_by_path(&["child".into(), "run".into()])
        .unwrap();
    let body = metadata.commands.nodes[child].body.as_ref().unwrap();
    assert_eq!(
        body.stdin.as_ref().map(|stream| stream.required),
        Some(true)
    );
    assert_eq!(
        body.stdout.as_ref().map(|stream| stream.required),
        Some(false)
    );
    let model = metadata.canonical_input_model(child).unwrap();
    let fields = model
        .fields
        .iter()
        .map(|field| match field.name.as_str() {
            "verbose" => SchemaValue::Bool(true),
            "name" => SchemaValue::String("Ada".into()),
            name => panic!("unexpected canonical field {name}"),
        })
        .collect();
    let input = TypedSchemaValue::new(model.record_schema, SchemaValue::Record { fields });
    let mut context = vec![];
    let result = invoker
        .invoke(
            &mut context,
            NativeToolInvocation {
                command_path: vec!["c".into(), "run".into()],
                input,
                caller: Caller::anonymous(),
                cancellation: NativeToolCancellation::from_observer(std::sync::Arc::new(Cancelled)),
                stdin: Some(Box::new(Input(Some(b"hello".to_vec())))),
                stdout: Some(Box::new(Output)),
                stderr: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        context,
        ["factory:true", "read", "write:hello", "finish", "Ada"]
    );
    assert_eq!(
        result.result.unwrap().value(),
        &SchemaValue::String(
            "true:Ada:Caller { original: Anonymous, immediate: Anonymous, tokens: [] }:true".into()
        )
    );
}

#[test]
fn both_generated_implementation_wrappers_expose_metadata() {
    assert_eq!(
        NativeChildImpl::<Vec<String>>(PhantomData)
            .native_tool_invoker()
            .metadata()
            .commands
            .nodes[0]
            .name,
        "native-child"
    );
    assert_eq!(
        NativeParentImpl::<Vec<String>>(PhantomData)
            .native_tool_invoker()
            .metadata()
            .commands
            .nodes[0]
            .name,
        "native-parent"
    );
}

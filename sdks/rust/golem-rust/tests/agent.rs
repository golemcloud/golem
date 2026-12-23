// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

test_r::enable!();

#[cfg(test)]
#[cfg(feature = "export_golem_agentic")]
#[test_r::sequential]
#[allow(clippy::disallowed_names)]
mod tests {
    use golem_rust::agentic::{
        AgentStream, AgentTypeName, Multimodal, MultimodalAdvanced, MultimodalCustom, Schema,
        SnapshotData, UnstructuredBinary, UnstructuredText,
    };
    use golem_rust::agentic::{
        HttpRequest, HttpResponse, HttpRouter, InvocationContext, Principal, create_webhook,
    };
    use golem_rust::golem_agentic::golem::agent::common::{
        AgentConfigDeclaration, AgentConfigSource, AgentMode, AgentType, AgentTypeKind,
        CachePolicy, EnabledSnapshotting, Snapshotting, SnapshottingConfig,
    };
    use golem_rust::golem_schema::http::wit::wire::{DurableStreamSlotSource, HttpRouteMode};
    use golem_rust::schema::VariantValuePayload;
    use golem_rust::{
        AllowedLanguages, AllowedMimeTypes, ConfigSchema, FromSchema, FromWire, IntoSchema,
        IntoWire, MultimodalSchema, WireSchema,
    };
    use golem_rust::{ScheduledTime, SchemaType, SchemaValue, http_router};
    use golem_rust::{
        agent_definition, agent_implementation,
        agentic::{BaseAgent, ExclusiveAgent},
    };
    use golem_rust_macro::{description, endpoint, prompt, read_only};
    use std::fmt::Debug;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_r::test;

    fn schema_value<T: IntoSchema>(value: T) -> SchemaValue {
        value.to_value()
    }

    fn decode_schema_value<T: Schema>(value: SchemaValue) -> T {
        T::from_schema_value(value, T::get_type()).unwrap()
    }

    fn wire_input(fields: Vec<SchemaValue>) -> golem_rust::schema::wit::wire::SchemaValueTree {
        golem_rust::encode_schema_value(&SchemaValue::Record { fields }).unwrap()
    }

    #[derive(FromWire, IntoWire, WireSchema)]
    #[schema(transparent)]
    struct WireOnlyValue(u32);

    #[derive(Debug, PartialEq, FromWire, IntoWire, WireSchema)]
    #[schema(transparent)]
    struct TransparentUnit(());

    impl IntoSchema for WireOnlyValue {
        fn type_id() -> golem_rust::schema::TypeId {
            <u32 as IntoSchema>::type_id()
        }

        fn register_in(_: &mut golem_rust::schema::SchemaBuilder) -> SchemaType {
            panic!("generated descriptors must not build the schema model")
        }

        fn to_value(&self) -> SchemaValue {
            panic!("generated invocation must not encode through the model")
        }
    }

    impl FromSchema for WireOnlyValue {
        fn from_value(_: &SchemaValue) -> Result<Self, golem_rust::schema::FromSchemaError> {
            panic!("generated invocation must not decode through the model")
        }
    }

    type CallerContext = InvocationContext;

    #[agent_definition(serial = true)]
    trait DirectDispatch {
        fn new(seed: WireOnlyValue, ctx: CallerContext) -> Self;
        fn run(
            &mut self,
            ctx: CallerContext,
            first: WireOnlyValue,
            second: Vec<Option<Result<u32, String>>>,
        ) -> WireOnlyValue;
        fn sync_unit(&mut self) -> TransparentUnit;
        async fn async_boxed_unit(&mut self) -> Box<TransparentUnit>;
    }

    struct DirectDispatchImpl {
        calls: usize,
    }

    #[agent_implementation]
    impl DirectDispatch for DirectDispatchImpl {
        fn new(seed: WireOnlyValue, ctx: CallerContext) -> Self {
            assert!(matches!(ctx.caller().immediate(), Principal::Anonymous));
            Self {
                calls: seed.0 as usize,
            }
        }

        fn run(
            &mut self,
            ctx: CallerContext,
            first: WireOnlyValue,
            second: Vec<Option<Result<u32, String>>>,
        ) -> WireOnlyValue {
            assert!(matches!(ctx.caller().immediate(), Principal::Anonymous));
            self.calls += 1;
            WireOnlyValue(
                first.0
                    + second
                        .into_iter()
                        .flatten()
                        .map(|value| value.unwrap_or_else(|s| s.len() as u32))
                        .sum::<u32>(),
            )
        }

        fn sync_unit(&mut self) -> TransparentUnit {
            self.calls += 1;
            TransparentUnit(())
        }

        async fn async_boxed_unit(&mut self) -> Box<TransparentUnit> {
            self.calls += 1;
            Box::new(TransparentUnit(()))
        }
    }

    #[test]
    fn generated_agent_descriptor_uses_wire_schema_and_omits_the_context_alias() {
        use golem_rust::golem_agentic::golem::agent::common::{FieldSource, InputSchema};
        use golem_rust::schema::wit::wire::SchemaTypeBody;
        let descriptor = golem_rust::agentic::get_agent_type_by_name(&AgentTypeName(
            "DirectDispatch".to_string(),
        ))
        .unwrap();
        assert!(descriptor.serial);
        let InputSchema::Parameters(fields) = &descriptor.constructor.input_schema;
        assert_eq!(
            fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["seed"]
        );
        assert!(matches!(
            descriptor.schema.type_nodes[fields[0].schema as usize].body,
            SchemaTypeBody::U32Type(None)
        ));
        assert!(matches!(fields[0].source, FieldSource::UserSupplied));
        let method = descriptor
            .methods
            .iter()
            .find(|method| method.name == "run")
            .unwrap();
        let InputSchema::Parameters(method_fields) = &method.input_schema;
        assert_eq!(
            method_fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    async fn generated_agent_dispatch_uses_direct_codecs_and_rejects_invalid_structure_before_calling()
     {
        use golem_rust::schema::wit::{direct, wire};
        #[derive(IntoWire)]
        struct Arguments {
            first: u32,
            second: Vec<Option<Result<u32, String>>>,
        }
        let input = || {
            direct::encode(&Arguments {
                first: 7,
                second: vec![Some(Err("fail".into())), None, Some(Ok(23))],
            })
            .unwrap()
        };
        let mut agent = DirectDispatchImpl::new(WireOnlyValue(0), InvocationContext::anonymous());
        let output = agent
            .invoke("run".to_string(), input(), InvocationContext::anonymous())
            .await
            .unwrap();
        assert_eq!(direct::decode::<u32>(output.value.unwrap()).unwrap(), 34);
        for mode in 0..4 {
            let mut bad = input();
            let wire::SchemaValueNode::RecordValue(fields) =
                &mut bad.value_nodes[bad.root as usize]
            else {
                panic!("record input")
            };
            match mode {
                0 => {
                    fields.pop();
                }
                1 => {
                    fields.push(fields[0]);
                }
                2 => {
                    fields[1] = fields[0];
                }
                _ => {
                    fields[0] = -1;
                }
            }
            assert!(
                agent
                    .invoke("run".to_string(), bad, InvocationContext::anonymous())
                    .await
                    .is_err()
            );
        }
        assert_eq!(agent.calls, 1);

        #[derive(IntoWire)]
        struct NoArguments {}
        let sync = agent
            .invoke(
                "sync_unit".to_string(),
                direct::encode(&NoArguments {}).unwrap(),
                InvocationContext::anonymous(),
            )
            .await
            .unwrap();
        assert!(sync.value.is_none());
        assert_eq!(
            direct::decode_result_payload::<TransparentUnit>(sync.value).unwrap(),
            TransparentUnit(())
        );
        let asynchronous = agent
            .invoke(
                "async_boxed_unit".to_string(),
                direct::encode(&NoArguments {}).unwrap(),
                InvocationContext::anonymous(),
            )
            .await
            .unwrap();
        assert!(asynchronous.value.is_none());
        assert_eq!(
            direct::decode_result_payload::<Box<TransparentUnit>>(asynchronous.value).unwrap(),
            Box::new(TransparentUnit(()))
        );
        assert_eq!(agent.calls, 3);
    }

    #[test]
    async fn generated_agent_constructor_uses_direct_codecs_and_checks_record_structure() {
        use golem_rust::agentic::with_agent_initiator;
        use golem_rust::schema::wit::{direct, wire};
        #[derive(IntoWire)]
        struct Arguments {
            seed: u32,
        }
        DirectDispatchImpl::__register_agent_type();
        let name = AgentTypeName("DirectDispatch".into());
        let input = || direct::encode(&Arguments { seed: 19 }).unwrap();
        assert!(
            with_agent_initiator(
                |initiator| async move {
                    initiator
                        .initiate(input(), InvocationContext::anonymous())
                        .await
                },
                &name
            )
            .await
            .is_ok()
        );
        for mode in 0..4 {
            let mut bad = input();
            let wire::SchemaValueNode::RecordValue(fields) =
                &mut bad.value_nodes[bad.root as usize]
            else {
                panic!("record input")
            };
            match mode {
                0 => {
                    fields.clear();
                }
                1 => {
                    fields.push(fields[0]);
                }
                2 => {
                    fields[0] = -1;
                }
                _ => {
                    bad.value_nodes[bad.root as usize] = wire::SchemaValueNode::BoolValue(false);
                }
            }
            assert!(
                with_agent_initiator(
                    |initiator| async move {
                        initiator
                            .initiate(bad, InvocationContext::anonymous())
                            .await
                    },
                    &name
                )
                .await
                .is_err()
            );
        }
    }

    #[derive(Clone, Debug, IntoSchema, FromSchema, FromWire, IntoWire, WireSchema)]
    struct Config {
        model: String,
    }

    #[agent_definition]
    trait SampleAgent: BaseAgent {
        fn new(init: String) -> Self;
        fn num(&self, i: String) -> u32;
    }

    struct SampleAgentImpl {
        _id: String,
    }

    #[agent_implementation]
    impl SampleAgent for SampleAgentImpl {
        fn new(init: String) -> Self {
            SampleAgentImpl { _id: init }
        }

        fn num(&self, _i: String) -> u32 {
            42
        }
    }

    struct AgentWithTypeParameterImpl<T> {
        _request_id: T,
    }

    #[agent_definition]
    trait AgentWithTypeParameter<T: Schema + Clone + Debug> {
        fn new(init: String) -> Self;
        fn num(&self, i: String) -> u32;
    }

    #[agent_implementation]
    impl AgentWithTypeParameter<String> for AgentWithTypeParameterImpl<String> {
        fn new(init: String) -> Self {
            AgentWithTypeParameterImpl { _request_id: init }
        }

        fn num(&self, _i: String) -> u32 {
            1
        }
    }

    struct AgentWithStaticMethodsImpl;

    #[agent_definition]
    trait AgentWithStaticMethods {
        fn new(init: UserId) -> Self;

        #[allow(unused)]
        fn foo(&self, param: String) -> String;

        #[allow(unused)]
        fn bar(&self, param: String) -> String;
        fn baz(&self, param: String) -> String;
    }

    #[agent_implementation]
    impl AgentWithStaticMethods for AgentWithStaticMethodsImpl {
        fn new(_init: UserId) -> Self {
            AgentWithStaticMethodsImpl
        }

        fn foo(&self, param: String) -> String {
            param
        }

        fn bar(&self, param: String) -> String {
            self.foo(param)
        }

        fn baz(&self, param: String) -> String {
            param
        }
    }

    #[agent_definition]
    trait AgentWithOnlyConstructor {
        fn new(init: UserId) -> Self;
    }

    struct AgentWithOnlyConstructorImpl;
    #[agent_implementation]
    impl AgentWithOnlyConstructor for AgentWithOnlyConstructorImpl {
        fn new(_init: UserId) -> Self {
            AgentWithOnlyConstructorImpl
        }
    }

    #[agent_definition]
    trait AgentWithOnlyStaticMethods {
        fn new(init: UserId) -> Self;

        #[allow(unused)]
        fn foo(&self) -> String;

        #[allow(unused)]
        fn bar(&self, param: String) -> String;
    }

    struct AgentWithOnlyStaticMethodsImpl;

    #[agent_implementation]
    impl AgentWithOnlyStaticMethods for AgentWithOnlyStaticMethodsImpl {
        fn new(_init: UserId) -> Self {
            AgentWithOnlyStaticMethodsImpl
        }
        fn foo(&self) -> String {
            self.bar("foo".to_string())
        }
        fn bar(&self, param: String) -> String {
            param
        }
    }

    #[agent_definition]
    trait FooAgent {
        fn new(init: UserId) -> Self;

        #[allow(unused)]
        fn foo(&self) -> String;
        fn bar(&self) -> String;
    }

    struct FooImpl;

    #[agent_implementation]
    impl FooAgent for FooImpl {
        // Use `FooImpl` instead of `Self` should work
        fn new(_init: UserId) -> FooImpl {
            FooImpl
        }
        fn foo(&self) -> String {
            "foo".to_string()
        }
        fn bar(&self) -> String {
            "bar".to_string()
        }
    }

    #[agent_definition(serial = true)]
    trait Echo {
        fn new(init: UserId, llm_config: Config) -> Self;

        fn echo_mut(&mut self, message: String) -> String;
        fn echo(&self, message: String) -> String;
        fn get_id(&self) -> String;
        fn echo_result(&self, result: Result<(), ()>) -> Result<(), ()>;
        fn echo_result_err(&self, result: Result<(), String>) -> Result<(), String>;
        fn echo_result_ok(&self, result: Result<String, ()>) -> Result<String, ()>;
        fn echo_option(&self, option: Option<String>) -> Option<String>;
        fn echo_multimodal_advanced(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage>;
        fn echo_multimodal(&self, input: Multimodal) -> Multimodal;
        fn echo_multimodal_custom(
            &self,
            input: MultimodalCustom<TextOrImage>,
        ) -> MultimodalCustom<TextOrImage>;

        fn echo_unstructured_text(&self, input: UnstructuredText) -> UnstructuredText;
        fn echo_unstructured_text_lc(
            &self,
            input: UnstructuredText<MyLang>,
        ) -> UnstructuredText<MyLang>;

        fn echo_unstructured_binary(
            &self,
            input: UnstructuredBinary<MyMimeType>,
        ) -> UnstructuredBinary<MyMimeType>;
    }

    struct EchoImpl {
        _id: UserId,
        _llm_config: Config,
    }

    #[derive(Debug, Clone, AllowedLanguages)]
    enum MyLang {
        #[code("de")]
        German,
        En,
    }

    #[derive(Debug, Clone, AllowedMimeTypes)]
    enum MyMimeType {
        #[mime_type("text/plain")]
        PlainText,
        #[mime_type("image/png")]
        PngImage,
    }

    #[test]
    fn direct_unstructured_codecs_preserve_roles_restrictions_and_values() {
        use golem_rust::schema::wit::{decode_graph, direct};

        fn check<
            T: Schema + Clone + golem_rust::FromWire + golem_rust::IntoWire + golem_rust::WireSchema,
        >(
            value: T,
        ) {
            let expected_schema = T::get_type().get_schema_graph().unwrap();
            assert_eq!(
                decode_graph(&direct::schema::<T>()).unwrap(),
                expected_schema
            );
            let expected = value.clone().to_schema_value().unwrap();
            let decoded = direct::decode::<T>(direct::encode(&value).unwrap()).unwrap();
            assert_eq!(decoded.to_schema_value().unwrap(), expected);
        }

        check(UnstructuredText::from_inline("Grüße", MyLang::German));
        check(UnstructuredText::from_inline_any("unrestricted"));
        check(UnstructuredText::<MyLang>::Url(
            "https://example.com/text".to_string(),
        ));
        check(UnstructuredBinary::from_inline(
            vec![0, 255, 19],
            MyMimeType::PngImage,
        ));
        check(UnstructuredBinary::<MyMimeType>::from_url(
            "https://example.com/image",
        ));
        check(UnstructuredBinary::from_inline(
            vec![3, 7],
            "application/test".to_string(),
        ));
    }

    #[test]
    fn direct_unstructured_codecs_reject_wrong_payloads_and_restrictions() {
        use golem_rust::schema::wit::{direct, wire};

        let text =
            UnstructuredText::from_inline("bonjour", golem_rust::agentic::AnyLanguage::new("fr"));
        assert!(
            direct::decode::<UnstructuredText<MyLang>>(direct::encode(&text).unwrap()).is_err()
        );
        let binary = UnstructuredBinary::from_inline(vec![5], "application/json".to_string());
        assert!(
            direct::decode::<UnstructuredBinary<MyMimeType>>(direct::encode(&binary).unwrap())
                .is_err()
        );

        for case in [0, 2] {
            let tree = || wire::SchemaValueTree {
                value_nodes: vec![
                    wire::SchemaValueNode::UrlValue("https://example.com".to_string()),
                    wire::SchemaValueNode::VariantValue(wire::VariantValuePayload {
                        case,
                        payload: Some(0),
                    }),
                ],
                root: 1,
            };
            assert!(direct::decode::<UnstructuredText<MyLang>>(tree()).is_err());
            assert!(direct::decode::<UnstructuredBinary<MyMimeType>>(tree()).is_err());
        }
        let without_mime = wire::SchemaValueTree {
            value_nodes: vec![
                wire::SchemaValueNode::BinaryValue(wire::BinaryValuePayload {
                    bytes: vec![41],
                    mime_type: None,
                }),
                wire::SchemaValueNode::VariantValue(wire::VariantValuePayload {
                    case: 0,
                    payload: Some(0),
                }),
            ],
            root: 1,
        };
        assert!(
            matches!(direct::decode::<UnstructuredBinary<MyMimeType>>(without_mime).unwrap(),
            UnstructuredBinary::Inline { data, mime_type: MyMimeType::PlainText } if data == [41])
        );
    }

    #[agent_implementation]
    impl Echo for EchoImpl {
        fn new(id: UserId, llm_config: Config) -> Self {
            EchoImpl {
                _id: id,
                _llm_config: llm_config,
            }
        }
        fn echo_mut(&mut self, message: String) -> String {
            format!("Echo: {}", message)
        }

        fn echo(&self, message: String) -> String {
            message.to_string()
        }

        fn get_id(&self) -> String {
            self.get_agent_id().uuid.to_string()
        }

        fn echo_result(&self, result: Result<(), ()>) -> Result<(), ()> {
            result
        }

        fn echo_result_err(&self, result: Result<(), String>) -> Result<(), String> {
            result
        }

        fn echo_result_ok(&self, result: Result<String, ()>) -> Result<String, ()> {
            result
        }

        fn echo_option(&self, option: Option<String>) -> Option<String> {
            option
        }

        fn echo_multimodal_advanced(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage> {
            input
        }

        fn echo_multimodal(&self, input: Multimodal) -> Multimodal {
            input
        }

        fn echo_multimodal_custom(
            &self,
            input: MultimodalCustom<TextOrImage>,
        ) -> MultimodalCustom<TextOrImage> {
            input
        }

        fn echo_unstructured_text(&self, input: UnstructuredText) -> UnstructuredText {
            input
        }
        fn echo_unstructured_text_lc(
            &self,
            input: UnstructuredText<MyLang>,
        ) -> UnstructuredText<MyLang> {
            input
        }

        fn echo_unstructured_binary(
            &self,
            input: UnstructuredBinary<MyMimeType>,
        ) -> UnstructuredBinary<MyMimeType> {
            input
        }

        async fn load_snapshot(
            _bytes: Vec<u8>,
            _context: golem_rust::agentic::SnapshotRestoreContext,
        ) -> Result<Self, String> {
            Ok(Self {
                _id: UserId {
                    id: "restored".to_string(),
                },
                _llm_config: Config {
                    model: "restored".to_string(),
                },
            })
        }

        async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
            Ok(vec![])
        }
    }

    // Test: #[agent_definition(mode = "ephemeral")]
    #[agent_definition(mode = "ephemeral")]
    trait EchoEphemeralExplicit {
        fn new(init: UserId) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct EchoEphemeralExplicitImpl {
        _id: UserId,
    }

    #[agent_implementation]
    impl EchoEphemeralExplicit for EchoEphemeralExplicitImpl {
        fn new(id: UserId) -> Self {
            EchoEphemeralExplicitImpl { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message.to_string()
        }
    }

    // Test: #[agent_definition(ephemeral)]
    #[agent_definition(ephemeral)]
    trait EchoEphemeralShorthand {
        fn new(init: UserId) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct EchoEphemeralShorthandImpl {
        _id: UserId,
    }

    #[agent_implementation]
    impl EchoEphemeralShorthand for EchoEphemeralShorthandImpl {
        fn new(id: UserId) -> Self {
            EchoEphemeralShorthandImpl { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message.to_string()
        }
    }

    // Test: #[agent_definition(mode = "durable")]
    #[agent_definition(mode = "durable")]
    trait EchoDurableExplicit {
        fn new(init: UserId) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct EchoDurableExplicitImpl {
        _id: UserId,
    }

    #[agent_implementation]
    impl EchoDurableExplicit for EchoDurableExplicitImpl {
        fn new(id: UserId) -> Self {
            EchoDurableExplicitImpl { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message.to_string()
        }
    }

    // Test: #[agent_definition] (default, should be durable)
    #[agent_definition]
    trait EchoDurableDefault {
        fn new(init: UserId) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct EchoDurableDefaultImpl {
        _id: UserId,
    }

    #[agent_implementation]
    impl EchoDurableDefault for EchoDurableDefaultImpl {
        fn new(id: UserId) -> Self {
            EchoDurableDefaultImpl { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message.to_string()
        }
    }

    #[agent_definition(serial = true)]
    trait EchoAsync {
        async fn new(init: UserId, llm_config: Config) -> Self;
        async fn echo_mut(&mut self, message: String) -> String;
        async fn echo(&self, message: String) -> String;
        async fn get_id(&self) -> String;
        async fn echo_result(&self, result: Result<(), ()>) -> Result<(), ()>;
        async fn echo_result_err(&self, result: Result<(), String>) -> Result<(), String>;
        async fn echo_result_ok(&self, result: Result<String, ()>) -> Result<String, ()>;
        async fn echo_option(&self, option: Option<String>) -> Option<String>;
        async fn echo_multimodal_custom(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage>;
        async fn echo_multimodal(&self, input: Multimodal) -> Multimodal;
        async fn echo_unstructured_text(&self, input: UnstructuredText) -> UnstructuredText;
        async fn echo_unstructured_text_lc(
            &self,
            input: UnstructuredText<MyLang>,
        ) -> UnstructuredText<MyLang>;
        async fn rpc_call(&self, string: String) -> String;
        async fn rpc_call_trigger(&self, string: String) -> String;
        async fn rpc_call_schedule(&self, string: String) -> String;
    }

    struct EchoAsyncImpl {
        id: UserId,
        llm_config: Config,
    }

    #[agent_implementation]
    impl EchoAsync for EchoAsyncImpl {
        async fn new(id: UserId, llm_config: Config) -> Self {
            EchoAsyncImpl { id, llm_config }
        }
        async fn echo_mut(&mut self, message: String) -> String {
            format!("Echo: {}", message)
        }

        async fn echo(&self, message: String) -> String {
            message.to_string()
        }

        async fn get_id(&self) -> String {
            self.get_agent_id().uuid.to_string()
        }

        async fn echo_result(&self, result: Result<(), ()>) -> Result<(), ()> {
            result
        }

        async fn echo_result_err(&self, result: Result<(), String>) -> Result<(), String> {
            result
        }

        async fn echo_result_ok(&self, result: Result<String, ()>) -> Result<String, ()> {
            result
        }

        async fn echo_option(&self, option: Option<String>) -> Option<String> {
            option
        }

        async fn echo_multimodal_custom(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage> {
            input
        }

        async fn echo_multimodal(&self, input: Multimodal) -> Multimodal {
            input
        }

        async fn echo_unstructured_text(&self, input: UnstructuredText) -> UnstructuredText {
            input
        }

        async fn echo_unstructured_text_lc(
            &self,
            input: UnstructuredText<MyLang>,
        ) -> UnstructuredText<MyLang> {
            input
        }

        async fn rpc_call(&self, string: String) -> String {
            let client = EchoClient::upsert(self.id.clone(), self.llm_config.clone()).await;
            client.echo(string).await
        }

        async fn rpc_call_trigger(&self, string: String) -> String {
            let client = EchoClient::upsert(self.id.clone(), self.llm_config.clone()).await;
            let invocation: golem_rust::Invocation<String> = client
                .trigger_echo(string)
                .await
                .expect("trigger accepts a stream-free input");
            invocation.id().to_string()
        }

        async fn rpc_call_schedule(&self, string: String) -> String {
            let client = EchoClient::upsert(self.id.clone(), self.llm_config.clone()).await;
            let invocation: golem_rust::Invocation<String> = client
                .schedule_echo(
                    string,
                    ScheduledTime {
                        seconds: 1,
                        nanoseconds: 1,
                    },
                )
                .await
                .expect("schedule accepts a stream-free input");
            invocation.id().to_string()
        }
    }

    #[agent_definition(serial = true)]
    trait AgentWithReservedMethods {
        fn new(init: String) -> Self;

        fn upsert(&self) -> String;

        async fn remote_upsert(&mut self) -> String;
    }

    struct AgentWithGetFunctionImpl {}

    #[agent_implementation]
    impl AgentWithReservedMethods for AgentWithGetFunctionImpl {
        fn new(_init: String) -> Self {
            AgentWithGetFunctionImpl {}
        }

        fn upsert(&self) -> String {
            "foo".to_string()
        }

        async fn remote_upsert(&mut self) -> String {
            let client = AgentWithReservedMethodsClient::upsert1("increment".to_string()).await;

            client.upsert().await
        }
    }

    mod aliased_agent_api {
        use super::agent_definition;

        #[agent_definition]
        pub trait CanonicallyNamedAgent {
            fn new(id: String) -> Self;
            fn ping(&self) -> String;
        }
    }

    use aliased_agent_api::CanonicallyNamedAgent as RenamedAgent;

    struct AliasedAgentImplementation {
        id: String,
    }

    #[agent_implementation]
    impl RenamedAgent for AliasedAgentImplementation {
        fn new(id: String) -> Self {
            Self { id }
        }

        fn ping(&self) -> String {
            self.id.clone()
        }
    }

    #[derive(IntoSchema, FromSchema, MultimodalSchema, FromWire, IntoWire, WireSchema)]
    enum TextOrImage {
        Text(String),
        Image(Vec<u8>),
    }

    #[allow(dead_code)]
    #[golem_rust::agent_client]
    trait MultimodalApi {
        fn echo(&self, input: Multimodal) -> Multimodal;
        fn echo_advanced(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage>;
        fn echo_custom(&self, input: MultimodalCustom<UserId>) -> MultimodalCustom<UserId>;
    }

    #[allow(dead_code)]
    #[golem_rust::agent_client(type_name = "MultimodalAgent")]
    trait FullMultimodalApi {
        fn new(input: Multimodal) -> Self;
        fn echo(&self, input: Multimodal) -> Multimodal;
        fn echo_advanced(
            &self,
            input: MultimodalAdvanced<TextOrImage>,
        ) -> MultimodalAdvanced<TextOrImage>;
        fn echo_custom(&self, input: MultimodalCustom<UserId>) -> MultimodalCustom<UserId>;
    }

    #[derive(golem_rust::Schema, Clone)]
    struct UserId {
        id: String,
    }

    #[allow(clippy::assertions_on_constants)]
    #[test] // only to verify that the agent compiles correctly
    fn test_agent_compilation() {
        assert!(true);
    }

    #[test]
    async fn test_aliased_agent_implementation_uses_canonical_agent_name() {
        use golem_rust::agentic::{get_agent_type_by_name, with_agent_initiator};

        AliasedAgentImplementation::__register_agent_type();

        let canonical_name = AgentTypeName("CanonicallyNamedAgent".to_string());
        let alias_name = AgentTypeName("RenamedAgent".to_string());

        let agent = AliasedAgentImplementation::new("id".to_string());

        assert!(get_agent_type_by_name(&canonical_name).is_some());
        assert!(get_agent_type_by_name(&alias_name).is_none());
        assert_eq!(agent.get_definition().type_name, canonical_name.0);

        let initiator_registered_under_canonical_name =
            with_agent_initiator(|_| async { true }, &canonical_name).await;
        assert!(initiator_registered_under_canonical_name);
    }

    #[test]
    fn multimodal_structured_values_are_ordered_list_variants() {
        let value = MultimodalAdvanced::new([
            TextOrImage::Image(vec![1, 2, 3]),
            TextOrImage::Text("hello".to_string()),
        ])
        .convert_to_schema_value()
        .unwrap();

        let SchemaValue::List { elements } = value else {
            panic!("expected multimodal schema list")
        };
        assert!(matches!(
            elements[0],
            SchemaValue::Variant(VariantValuePayload { case: 1, .. })
        ));
        assert!(matches!(
            elements[1],
            SchemaValue::Variant(VariantValuePayload { case: 0, .. })
        ));

        let duplicate = MultimodalAdvanced::new([
            TextOrImage::Text("first".to_string()),
            TextOrImage::Text("second".to_string()),
        ]);
        assert!(duplicate.convert_to_schema_value().is_ok());

        let missing_image = MultimodalAdvanced::new([TextOrImage::Text("only text".to_string())]);
        assert!(missing_image.convert_to_schema_value().is_ok());
    }

    #[test]
    fn multimodal_agent_client_schemas_and_values_match_wire() {
        use golem_rust::agentic::{BasicModality, CustomModality};
        use golem_rust::schema::wit::{decode_graph, direct};

        fn assert_model_matches_wire<T: IntoSchema + FromSchema + WireSchema + IntoWire>(
            value: T,
            role: golem_rust::schema::Role,
        ) {
            let model = golem_rust::schema::try_into_schema_graph::<T>().unwrap();
            assert_eq!(decode_graph(&direct::schema::<T>()).unwrap(), model);
            assert_eq!(model.root.metadata().role, Some(role));

            let wire_value =
                golem_rust::decode_schema_value(direct::encode(&value).unwrap()).unwrap();
            assert_eq!(value.to_value(), wire_value);
            golem_rust::SchemaRef::new(model)
                .validate_value(&wire_value)
                .unwrap();
            assert_eq!(T::from_value(&wire_value).unwrap().to_value(), wire_value);
        }

        MultimodalApiClient::client_definition().unwrap();
        assert_model_matches_wire(
            Multimodal::new([
                BasicModality::data(r#"{"pages":3}"#),
                BasicModality::binary(vec![0, 255, 7], "image/png"),
                BasicModality::text("caption".to_string()),
                BasicModality::url("https://example.com/report.pdf"),
            ]),
            golem_rust::schema::Role::StandardMultimodal,
        );
        assert_model_matches_wire(
            MultimodalAdvanced::new([
                TextOrImage::Image(vec![1, 2, 3]),
                TextOrImage::Text("first".to_string()),
                TextOrImage::Text("second".to_string()),
            ]),
            golem_rust::schema::Role::Multimodal,
        );
        assert_model_matches_wire(
            MultimodalCustom::new([
                CustomModality::custom(UserId {
                    id: "user-42".to_string(),
                }),
                CustomModality::text("caption".to_string()),
                CustomModality::binary(vec![3, 2, 1], "image/png"),
            ]),
            golem_rust::schema::Role::Multimodal,
        );
    }

    #[test]
    async fn base_agent_invoke_accepts_multimodal_schema_value_inside_parameter_record() {
        EchoImpl::__register_agent_type();

        let mut agent = EchoImpl::new(
            UserId {
                id: "id".to_string(),
            },
            Config {
                model: "model".to_string(),
            },
        );
        let input = MultimodalAdvanced::new([
            TextOrImage::Image(vec![1, 2, 3]),
            TextOrImage::Text("hello".to_string()),
        ])
        .convert_to_schema_value()
        .unwrap();

        let output = agent
            .invoke(
                "echo_multimodal_advanced".to_string(),
                wire_input(vec![input]),
                InvocationContext::anonymous(),
            )
            .await
            .unwrap()
            .value
            .unwrap();

        let SchemaValue::List { elements } = golem_rust::schema::wit::decode_value(output).unwrap()
        else {
            panic!("expected multimodal output schema list")
        };
        assert!(matches!(
            elements[0],
            SchemaValue::Variant(VariantValuePayload { case: 1, .. })
        ));
        assert!(matches!(
            elements[1],
            SchemaValue::Variant(VariantValuePayload { case: 0, .. })
        ));
    }

    #[test]
    async fn base_agent_invoke_rejects_extra_parameter_record_fields() {
        EchoImpl::__register_agent_type();

        let mut agent = EchoImpl::new(
            UserId {
                id: "id".to_string(),
            },
            Config {
                model: "model".to_string(),
            },
        );

        let result = agent
            .invoke(
                "echo".to_string(),
                wire_input(vec![
                    SchemaValue::String("hello".to_string()),
                    SchemaValue::String("extra".to_string()),
                ]),
                InvocationContext::anonymous(),
            )
            .await;

        assert!(result.is_err());
    }

    #[agent_definition]
    trait StreamingAgent {
        fn new() -> Self;
        async fn combine(
            &self,
            prefix: String,
            first: AgentStream<String>,
            second: AgentStream<u32>,
        ) -> String;
        fn forward(&self, stream: AgentStream<String>) -> AgentStream<String>;
    }

    struct StreamingAgentImpl;

    #[agent_implementation]
    impl StreamingAgent for StreamingAgentImpl {
        fn new() -> Self {
            Self
        }

        async fn combine(
            &self,
            prefix: String,
            first: AgentStream<String>,
            second: AgentStream<u32>,
        ) -> String {
            let (first, _first_outcome) = first.into_raw().await.unwrap();
            let (second, _second_outcome) = second.into_raw().await.unwrap();
            let first = first.take_handle();
            let second = second.take_handle();
            format!("{prefix}:{first}:{second}")
        }

        fn forward(&self, stream: AgentStream<String>) -> AgentStream<String> {
            stream
        }
    }

    #[test]
    fn agent_stream_schema_retains_element_graph() {
        #[derive(IntoSchema, FromSchema)]
        struct Element {
            value: String,
        }

        let golem_rust::agentic::StructuredSchema::Default(graph) =
            <AgentStream<Element> as Schema>::get_type();
        assert!(matches!(
            graph.root,
            SchemaType::Stream { inner: Some(_), .. }
        ));
    }

    #[test]
    fn agent_stream_type_ids_agree_on_the_schema_and_wire_paths() {
        #[derive(IntoSchema, WireSchema)]
        #[schema(named = "example.StreamHolder")]
        struct Holder<T> {
            stream: T,
        }

        assert_eq!(
            <AgentStream<String> as WireSchema>::wire_type_id(),
            <AgentStream<String> as IntoSchema>::type_id().0
        );
        assert_eq!(
            <Holder<AgentStream<u32>> as WireSchema>::wire_type_id(),
            <Holder<AgentStream<u32>> as IntoSchema>::type_id().0
        );
    }

    #[test]
    async fn agent_stream_dispatch_rejects_missing_streams() {
        StreamingAgentImpl::__register_agent_type();
        let agent = StreamingAgentImpl::new();
        let scalar = wire_input(vec![SchemaValue::String("p".to_string())]);
        assert!(
            agent
                .invoke(
                    "combine".to_string(),
                    scalar,
                    InvocationContext::anonymous()
                )
                .await
                .is_err()
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn assert_forwarded_stream_identity(agent: &mut impl BaseAgent) {
        use golem_rust::schema::wit::wire::{SchemaValueNode, SchemaValueStream, SchemaValueTree};
        let input = SchemaValueTree {
            value_nodes: vec![
                SchemaValueNode::RecordValue(vec![1]),
                SchemaValueNode::StreamValue(unsafe { SchemaValueStream::from_handle(59) }),
            ],
            root: 0,
        };
        let output = agent
            .invoke("forward".to_string(), input, InvocationContext::anonymous())
            .await
            .unwrap()
            .value
            .unwrap();
        assert_eq!(output.value_nodes.len(), 1);
        match output.value_nodes.into_iter().next().unwrap() {
            SchemaValueNode::StreamValue(stream) => assert_eq!(stream.take_handle(), 59),
            _ => panic!("expected forwarded stream"),
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn agent_stream_dispatch_preserves_forwarded_stream_identity() {
        StreamingAgentImpl::__register_agent_type();
        let mut agent = StreamingAgentImpl::new();
        assert_forwarded_stream_identity(&mut agent).await;
    }

    type AliasedAgentStream<T> = AgentStream<T>;

    #[agent_definition]
    trait AliasedStreamingAgent {
        fn new() -> Self;
        fn forward(&self, stream: AliasedAgentStream<String>) -> AliasedAgentStream<String>;
    }

    struct AliasedStreamingAgentImpl;

    #[agent_implementation]
    impl AliasedStreamingAgent for AliasedStreamingAgentImpl {
        fn new() -> Self {
            Self
        }

        fn forward(&self, stream: AliasedAgentStream<String>) -> AliasedAgentStream<String> {
            stream
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    async fn agent_stream_alias_dispatches_through_recursive_value_tree() {
        AliasedStreamingAgentImpl::__register_agent_type();
        let mut agent = AliasedStreamingAgentImpl::new();
        assert_forwarded_stream_identity(&mut agent).await;
    }

    #[agent_definition]
    trait NativeStreamStateShadowAgent {
        fn new() -> Self;
        fn echo(&self, in_streams: String) -> String;
    }

    struct NativeStreamStateShadowAgentImpl;

    #[agent_implementation]
    impl NativeStreamStateShadowAgent for NativeStreamStateShadowAgentImpl {
        fn new() -> Self {
            Self
        }

        fn echo(&self, in_streams: String) -> String {
            in_streams
        }
    }

    #[test]
    async fn method_parameter_named_in_streams_does_not_shadow_abi_state() {
        NativeStreamStateShadowAgentImpl::__register_agent_type();
        let agent = NativeStreamStateShadowAgentImpl::new();

        let invocation = agent
            .invoke(
                "echo".to_string(),
                wire_input(vec![SchemaValue::String("payload".to_string())]),
                InvocationContext::anonymous(),
            )
            .await
            .expect("a scalar parameter name must not affect native stream validation");

        assert_eq!(
            golem_rust::schema::wit::direct::decode::<String>(invocation.value.unwrap()).unwrap(),
            "payload"
        );
    }

    #[agent_definition(serial = true)]
    #[description("a descriptive agent")]
    pub trait DescriptiveAgent {
        #[description("new constructor")]
        #[prompt("new prompt")]
        fn new(name: String) -> Self;

        #[description("increment description")]
        #[prompt("increment prompt")]
        fn increment(&mut self) -> u32;
    }

    struct DescriptiveAgentImpl {}

    #[agent_implementation]
    impl DescriptiveAgent for DescriptiveAgentImpl {
        fn new(_name: String) -> Self {
            DescriptiveAgentImpl {}
        }

        fn increment(&mut self) -> u32 {
            1
        }
    }

    #[allow(unused)]
    #[derive(ConfigSchema)]
    struct ConfigAgentConfigNested {
        foo: String,
        bar: i32,
        #[config_schema(secret)]
        nested_secret: golem_rust::agentic::Secret<bool>,
    }

    #[allow(unused)]
    #[derive(ConfigSchema)]
    struct ConfigAgentConfig {
        url: String,
        port: u32,
        #[config_schema(nested)]
        nested: ConfigAgentConfigNested,
        #[config_schema(secret)]
        api_key: golem_rust::agentic::Secret<String>,
    }

    #[agent_definition]
    trait ConfigAgent: BaseAgent {
        fn new(#[agent_config] config: golem_rust::agentic::Config<ConfigAgentConfig>) -> Self;
    }

    struct ConfigAgentImpl;

    #[agent_implementation]
    impl ConfigAgent for ConfigAgentImpl {
        fn new(#[agent_config] _config: golem_rust::agentic::Config<ConfigAgentConfig>) -> Self {
            Self
        }
    }

    #[allow(dead_code)]
    async fn generated_clients_create_with_config_and_env(
        agent_id: &golem_rust::AgentId,
    ) -> Result<(), golem_rust::GolemReflectError> {
        let created = ConfigAgentClient::create(golem_rust::CreateOptions {
            keyed: true,
            config: ConfigAgentConfigRpc {
                url: Some("http://localhost".to_string()),
                port: Some(8080),
                nested: Default::default(),
            },
            env: vec![("MODE".to_string(), "test".to_string())],
        })
        .await?;
        let _: golem_rust::AgentId = created.agent_id().await?;
        let _ = ConfigAgentClient::create(Default::default()).await?;
        let _ = ConfigAgentClient::get_by_id(agent_id).await?;
        let _ = ConfigAgentClient::upsert().await;
        let _ = ConfigAgentClient::bind_self().await?;
        Ok(())
    }

    #[test]
    fn test_agent_description_and_prompts() {
        DescriptiveAgentImpl::__register_agent_type();

        let agent_name = AgentTypeName("DescriptiveAgent".to_string());

        let agent =
            golem_rust::agentic::get_agent_type_by_name(&agent_name).expect("Agent type not found");

        let increment_method = agent.methods.first().expect("increment method not found");

        assert_eq!(agent.description, "a descriptive agent");

        assert_eq!(agent.constructor.description, "new constructor");

        assert_eq!(
            agent.constructor.prompt_hint,
            Some("new prompt".to_string())
        );

        assert_eq!(increment_method.description, "increment description");

        assert_eq!(
            increment_method.prompt_hint,
            Some("increment prompt".to_string())
        );
    }

    #[test]
    fn test_agent_modes() {
        use golem_rust::agentic::get_all_agent_types;

        let agent_types = get_all_agent_types();

        // Helper to find an agent type by name
        let find_agent =
            |name: &str| -> Option<&AgentType> { agent_types.iter().find(|a| a.type_name == name) };

        // Test: default (no attribute) should be Durable
        if let Some(agent) = find_agent("EchoDurableDefault") {
            assert_eq!(
                &agent.mode,
                &AgentMode::Durable,
                "EchoDurableDefault should be Durable"
            );
        }

        // Test: mode = "durable" should be Durable
        if let Some(agent) = find_agent("EchoDurableExplicit") {
            assert_eq!(
                &agent.mode,
                &AgentMode::Durable,
                "EchoDurableExplicit should be Durable"
            );
        }

        // Test: ephemeral shorthand should be Ephemeral
        if let Some(agent) = find_agent("EchoEphemeralShorthand") {
            assert_eq!(
                &agent.mode,
                &AgentMode::Ephemeral,
                "EchoEphemeralShorthand should be Ephemeral"
            );
        }

        // Test: mode = "ephemeral" should be Ephemeral
        if let Some(agent) = find_agent("EchoEphemeralExplicit") {
            assert_eq!(
                &agent.mode,
                &AgentMode::Ephemeral,
                "EchoEphemeralExplicit should be Ephemeral"
            );
        }
    }

    #[agent_definition(
        mount = "/c/{instance}",
        agent_id(path = "instance"),
        create_route = "/c",
        filesystem_bindings = [("/state", "/state")]
    )]
    trait SelectedPathAgent {
        fn new(instance: String) -> Self;
        #[endpoint(get = "/read")]
        fn read(&self) -> String;
    }
    struct SelectedPathAgentImpl(String);
    #[agent_implementation]
    impl SelectedPathAgent for SelectedPathAgentImpl {
        fn new(instance: String) -> Self {
            Self(instance)
        }
        fn read(&self) -> String {
            self.0.clone()
        }
    }

    #[agent_definition(mount = "/c", agent_id(query = "instance"), create_route = "/c/create", filesystem_bindings = [("/state", "/state")])]
    trait SelectedQueryAgent {
        fn new(customer: String) -> Self;
        #[endpoint(get = "/read")]
        fn read(&self) -> String;
        #[endpoint(post = "/body")]
        fn body(&self, instance: String) -> String;
        #[endpoint(get = "/header", headers("X-Filter" = "instance"))]
        fn header(&self, instance: String) -> String;
        #[endpoint(get = "/path/{instance}")]
        fn path(&self, instance: String) -> String;
        #[endpoint(get = "/query?filter={instance}")]
        fn query(&self, instance: String) -> String;
        #[endpoint(get = "/stream")]
        fn stream(&self, instance: golem_rust::agentic::AgentStream<String>);
    }
    struct SelectedQueryAgentImpl(String);
    #[agent_implementation]
    impl SelectedQueryAgent for SelectedQueryAgentImpl {
        fn new(customer: String) -> Self {
            Self(customer)
        }
        fn read(&self) -> String {
            self.0.clone()
        }
        fn body(&self, instance: String) -> String {
            instance
        }
        fn header(&self, instance: String) -> String {
            instance
        }
        fn path(&self, instance: String) -> String {
            instance
        }
        fn query(&self, instance: String) -> String {
            instance
        }
        fn stream(&self, _instance: golem_rust::agentic::AgentStream<String>) {}
    }

    #[test]
    fn agent_id_http_metadata_from_public_macros() {
        use golem_rust::golem_agentic::golem::agent::common::{
            AgentIdBinding, AgentIdBindingDetails, PathSegment,
        };
        SelectedPathAgentImpl::__register_agent_type();
        SelectedQueryAgentImpl::__register_agent_type();
        let agents = golem_rust::agentic::get_all_agent_types();
        for (name, expected, create_segments) in [
            (
                "SelectedPathAgent",
                AgentIdBinding::Path(AgentIdBindingDetails {
                    name: "instance".into(),
                }),
                vec!["c"],
            ),
            (
                "SelectedQueryAgent",
                AgentIdBinding::Query(AgentIdBindingDetails {
                    name: "instance".into(),
                }),
                vec!["c", "create"],
            ),
        ] {
            let agent = agents.iter().find(|a| a.type_name == name).unwrap();
            let actual = agent
                .http_mount
                .as_ref()
                .unwrap()
                .agent_id_binding
                .as_ref()
                .unwrap();
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(&expected)
            );
            let (AgentIdBinding::Path(actual) | AgentIdBinding::Query(actual)) = actual;
            let (AgentIdBinding::Path(expected) | AgentIdBinding::Query(expected)) = expected;
            assert_eq!(actual.name, expected.name);
            let create_route = agent
                .http_mount
                .as_ref()
                .unwrap()
                .create_route
                .as_ref()
                .unwrap();
            assert_eq!(create_route.len(), create_segments.len());
            for (actual, expected) in create_route.iter().zip(create_segments) {
                assert!(
                    matches!(actual, PathSegment::Segment(golem_schema::http::wit::wire::PathSegment::Literal(value)) if value == expected)
                );
            }
            assert_eq!(
                agent.http_mount.as_ref().unwrap().filesystem_bindings.len(),
                1
            );
            let golem_rust::golem_agentic::golem::agent::common::InputSchema::Parameters(fields) =
                &agent.constructor.input_schema;
            assert_eq!(
                fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
                vec![if name == "SelectedPathAgent" {
                    "instance"
                } else {
                    "customer"
                }]
            );
        }
    }

    #[test]
    fn query_id_rejects_only_actual_implicit_query_collision() {
        use golem_rust::golem_agentic::golem::agent::common::HttpMethod;
        use golem_schema::http::wit::wire as http;
        SelectedQueryAgentImpl::__register_agent_type();
        let get_agent = || {
            golem_rust::agentic::get_all_agent_types()
                .into_iter()
                .find(|agent| agent.type_name == "SelectedQueryAgent")
                .unwrap()
        };
        let mut agent = get_agent();
        assert!(golem_rust::agentic::validate_wire_agent_http(&agent).is_ok());
        let extended =
            golem_rust::agentic::ExtendedAgentType::from_agent_type(get_agent()).unwrap();
        let stream = extended
            .methods
            .iter()
            .find(|method| method.name == "stream")
            .unwrap();
        assert!(
            golem_rust::agentic::validate_http_endpoint(
                "SelectedQueryAgent",
                stream,
                extended.http_mount.as_ref()
            )
            .is_ok()
        );
        let mut explicit = get_agent();
        explicit
            .methods
            .iter_mut()
            .find(|method| method.name == "stream")
            .unwrap()
            .http_endpoint[0]
            .query_vars
            .push(http::QueryVariable {
                query_param_name: "instance".into(),
                variable_name: "instance".into(),
            });
        assert!(golem_rust::agentic::validate_wire_agent_http(&explicit).is_err());
        for method in [
            http::HttpMethod::Get,
            http::HttpMethod::Head,
            http::HttpMethod::Delete,
        ] {
            agent
                .methods
                .iter_mut()
                .find(|method| method.name == "body")
                .unwrap()
                .http_endpoint[0]
                .http_method = HttpMethod::Method(method);
            assert!(
                golem_rust::agentic::validate_wire_agent_http(&agent)
                    .unwrap_err()
                    .contains("conflicts")
            );
        }
    }

    #[agent_definition(
        mount = "/chats/{agent-type}/{foo}/{bar}",
        webhook_suffix = "/{agent-type}/events/{foo}/{bar}",
        auth = true,
        phantom_agent = true,
        cors = ["https://app.acme.com", "https://staging.acme.com"],
    )]
    trait ComplexHttpAgent {
        fn new(foo: String, bar: String) -> Self;

        #[endpoint(
        get = "/path-and-header/{resource_id}",
        headers("X-Request-ID" = "request_id")
        )]
        fn path_and_header(&self, resource_id: String, request_id: String) -> String;

        #[endpoint(
            get = "/greet?l={location}&n={name}",
            mode = "sse",
            durable_streams(
                input("location", name = "messages"),
                output(
                    "$result",
                    name = "results",
                    content_type = "application/vnd.golem.events"
                ),
                max_concurrent_readers_per_stream = 8,
                max_append_requests_per_second_per_stream = 25,
            )
        )]
        fn greet1(&self, location: String, name: String) -> String;

        #[endpoint(get = "/greet?l={location}&n={name}")]
        #[endpoint(get = "/greet?lx={location}&nm={name}", cors = ["*"], auth = true, headers("X-Foo" = "location", "X-Bar" = "name"))]
        fn greet2(&self, location: String, name: String) -> String;

        #[endpoint(get = "/greet/{name}/{*file_path}")]
        fn greet3(&self, name: String, file_path: String) -> String;

        #[endpoint(get = "/")]
        fn empty_path(&self);
    }

    struct AgentWithHttpMountImpl {}

    #[agent_implementation]
    impl ComplexHttpAgent for AgentWithHttpMountImpl {
        fn new(_foo: String, _bar: String) -> Self {
            AgentWithHttpMountImpl {}
        }

        fn path_and_header(&self, _resource_id: String, _request_id: String) -> String {
            "foo".to_string()
        }

        fn greet1(&self, _location: String, _name: String) -> String {
            "foo".to_string()
        }

        fn greet2(&self, _location: String, _name: String) -> String {
            "bar".to_string()
        }

        fn greet3(&self, _name: String, _file_path: String) -> String {
            "baz".to_string()
        }

        fn empty_path(&self) {}
    }

    #[test]
    fn test_agent_with_http() {
        use golem_rust::agentic::get_all_agent_types;

        let agent_types = get_all_agent_types();

        let agent = agent_types
            .iter()
            .find(|a| a.type_name == "ComplexHttpAgent")
            .expect("ComplexHttpAgent not found");

        assert!(
            agent.http_mount.is_some(),
            "HTTP mount details should be set"
        );

        assert_eq!(
            agent.http_mount.as_ref().map(|hm| hm.phantom_agent),
            Some(true),
            "Agent phantom property should be set"
        );

        assert!(
            !agent.methods.is_empty(),
            "Agent should have methods defined"
        );

        assert!(
            agent.methods.iter().all(|m| !m.http_endpoint.is_empty()),
            "All methods should have HTTP endpoint details"
        );

        assert!(agent.methods.iter().all(|m| !m.http_endpoint.is_empty()),);

        let greet1 = agent
            .methods
            .iter()
            .find(|method| method.name == "greet1")
            .unwrap();
        let options = greet1.http_endpoint[0].durable_streams.as_ref().unwrap();
        assert_eq!(options.slots.len(), 2);
        assert!(
            matches!(&options.slots[0].source, DurableStreamSlotSource::Input(slot) if slot == "location")
        );
        assert_eq!(options.slots[0].name.as_deref(), Some("messages"));
        assert_eq!(options.slots[0].content_type, None);
        assert!(
            matches!(&options.slots[1].source, DurableStreamSlotSource::Output(slot) if slot == "$result")
        );
        assert_eq!(options.slots[1].name.as_deref(), Some("results"));
        assert_eq!(
            options.slots[1].content_type.as_deref(),
            Some("application/vnd.golem.events")
        );
        assert_eq!(greet1.http_endpoint[0].mode, Some(HttpRouteMode::Sse));
        let load = options.load.as_ref().unwrap();
        assert_eq!(load.max_concurrent_readers_per_stream, Some(8));
        assert_eq!(load.max_append_requests_per_second_per_stream, Some(25));

        let greet2 = agent
            .methods
            .iter()
            .find(|method| method.name == "greet2")
            .unwrap();
        assert!(
            greet2
                .http_endpoint
                .iter()
                .all(|endpoint| endpoint.durable_streams.is_none() && endpoint.mode.is_none())
        );
    }

    #[agent_definition(mount = "/chats/{agent-type}")]
    trait SimpleHttpAgent {
        fn new() -> Self;

        #[endpoint(get = "/green/{name}")]
        fn greet(&self, name: String) -> String;
    }

    struct SimpleHttpAgentImpl;

    #[agent_implementation]
    impl SimpleHttpAgent for SimpleHttpAgentImpl {
        fn new() -> Self {
            SimpleHttpAgentImpl
        }

        fn greet(&self, name: String) -> String {
            format!("Hello, {}!", name)
        }
    }

    // Injected InvocationContext compilation tests
    // InvocationContext last parameter
    #[agent_definition]
    pub trait AgentWithContextInjection1 {
        fn new(name: String, ctx: InvocationContext) -> Self;

        fn foo(&self, name: String, ctx: InvocationContext) -> String;
    }

    pub struct AgentWithContextInjection1Impl;

    #[agent_implementation]
    impl AgentWithContextInjection1 for AgentWithContextInjection1Impl {
        fn new(_name: String, _ctx: InvocationContext) -> Self {
            Self
        }

        fn foo(&self, name: String, _ctx: InvocationContext) -> String {
            name
        }
    }

    // Injected InvocationContext compilation tests
    #[agent_definition]
    pub trait AgentWithContextInjection2 {
        fn new(name: String, text1: u64, ctx: InvocationContext, text: String) -> Self;

        fn foo(&self, name: String, num: u64, ctx: InvocationContext, text: String) -> String;
    }

    pub struct AgentWithContextInjection2Impl;

    #[agent_implementation]
    impl AgentWithContextInjection2 for AgentWithContextInjection2Impl {
        fn new(_name: String, _text1: u64, _ctx: InvocationContext, _text: String) -> Self {
            Self
        }

        fn foo(&self, name: String, _num: u64, _ctx: InvocationContext, _text: String) -> String {
            name
        }
    }

    #[agent_definition]
    pub trait AgentWithContextInjection3 {
        fn new(name: String, text1: u64, ctx: InvocationContext, text: Option<String>) -> Self;

        fn foo(
            &self,
            name: String,
            text1: u64,
            ctx: InvocationContext,
            text: Option<String>,
        ) -> String;

        fn foo_without_context_1(&self, name: String, num: u64) -> String;
        fn foo_without_context_2(&self, name: String, num: u64, text: String) -> String;
        fn foo_without_context_3(&self, name: String, num: u64, text: Option<String>) -> String;
        fn foo_without_context_4(
            &self,
            name: String,
            num: u64,
            text1: Option<String>,
            text2: Option<String>,
        ) -> String;
        fn foo_without_context_5(&self, name: String, num: u64, text: Option<String>) -> String;
    }

    pub struct AgentWithContextInjection5Impl;

    #[agent_implementation]
    impl AgentWithContextInjection3 for AgentWithContextInjection5Impl {
        fn new(_name: String, _text1: u64, _ctx: InvocationContext, _text: Option<String>) -> Self {
            Self
        }

        fn foo(
            &self,
            name: String,
            _text1: u64,
            _ctx: InvocationContext,
            _text: Option<String>,
        ) -> String {
            name
        }

        fn foo_without_context_1(&self, name: String, _num: u64) -> String {
            name
        }

        fn foo_without_context_2(&self, name: String, _num: u64, _text: String) -> String {
            name
        }

        fn foo_without_context_3(&self, name: String, _num: u64, _text: Option<String>) -> String {
            name
        }

        fn foo_without_context_4(
            &self,
            name: String,
            _num: u64,
            _text1: Option<String>,
            _text2: Option<String>,
        ) -> String {
            name
        }

        fn foo_without_context_5(&self, name: String, _num: u64, _text: Option<String>) -> String {
            name
        }
    }

    #[agent_definition]
    pub trait RemoteAgentWithContext {
        fn new(name: String, ctx: InvocationContext) -> Self;
        async fn foo(&self, name: String) -> String;
    }

    pub struct RemoteAgentWithContextImpl;

    #[agent_implementation]
    impl RemoteAgentWithContext for RemoteAgentWithContextImpl {
        fn new(_name: String, _ctx: InvocationContext) -> Self {
            Self
        }

        async fn foo(&self, name: String) -> String {
            AgentWithContextInjection1Client::upsert(name.clone())
                .await
                .foo(name.clone())
                .await;

            AgentWithContextInjection2Client::upsert(name.clone(), 1, "required".into())
                .await
                .foo(name.clone(), 1, "required".into())
                .await;

            AgentWithContextInjection3Client::upsert(name.clone(), 1, Some("not-undefined".into()))
                .await
                .foo_without_context_1("name".into(), 1)
                .await;

            "finished".into()
        }
    }

    #[agent_definition]
    pub trait WebhookAgent {
        fn new(name: String) -> Self;

        async fn create_webhook_and_trigger(&self) -> String;
    }

    fn webhook_placeholder(_url: &str) -> String {
        "webhook triggered".to_string()
    }

    pub struct WebhookAgentImpl;

    #[agent_implementation]
    impl WebhookAgent for WebhookAgentImpl {
        fn new(_name: String) -> Self {
            Self
        }

        async fn create_webhook_and_trigger(&self) -> String {
            let webhook = create_webhook()
                .await
                .expect("webhook creation should be allowed");

            webhook_placeholder(webhook.url());

            let request = webhook.await;

            request.json().unwrap()
        }
    }

    #[agent_definition]
    trait AgentSnapshottingDefault {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct AgentSnapshottingDefaultImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingDefault for AgentSnapshottingDefaultImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "disabled")]
    trait AgentSnapshottingDisabled {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct AgentSnapshottingDisabledImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingDisabled for AgentSnapshottingDisabledImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "enabled")]
    trait AgentSnapshottingEnabled {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct AgentSnapshottingEnabledImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingEnabled for AgentSnapshottingEnabledImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "periodic(5s)")]
    trait AgentSnapshottingPeriodic {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct AgentSnapshottingPeriodicImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingPeriodic for AgentSnapshottingPeriodicImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "every(10)")]
    trait AgentSnapshottingEveryN {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct AgentSnapshottingEveryNImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingEveryN for AgentSnapshottingEveryNImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "periodic(5s)", snapshot_kind = "runtime-image")]
    trait AgentSnapshottingRuntimeImage {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    // No serde derives: runtime image snapshots need no snapshot serialization.
    struct AgentSnapshottingRuntimeImageImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingRuntimeImage for AgentSnapshottingRuntimeImageImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshot_kind = "application", snapshotting = "every(3)")]
    trait AgentSnapshottingApplicationKind {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct AgentSnapshottingApplicationKindImpl {
        _id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingApplicationKind for AgentSnapshottingApplicationKindImpl {
        fn new(id: String) -> Self {
            Self { _id: id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
    }

    #[agent_definition(snapshotting = "every(2)", snapshot_kind = "runtime-image")]
    trait AgentSnapshottingHooksRuntimeImage {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct AgentSnapshottingHooksRuntimeImageImpl {
        id: String,
    }

    #[agent_implementation]
    impl AgentSnapshottingHooksRuntimeImage for AgentSnapshottingHooksRuntimeImageImpl {
        fn new(id: String) -> Self {
            Self { id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
        async fn load_snapshot(
            bytes: Vec<u8>,
            _context: golem_rust::agentic::SnapshotRestoreContext,
        ) -> Result<Self, String> {
            Ok(Self {
                id: String::from_utf8(bytes).map_err(|e| e.to_string())?,
            })
        }
        async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
            Ok(self.id.as_bytes().to_vec())
        }
    }

    #[agent_definition(snapshotting = "periodic(1s)")]
    trait ByteHooksAgent {
        fn new(init: String) -> Self;
        fn echo(&self, message: String) -> String;
    }

    struct ByteHooksAgentImpl {
        id: String,
    }

    #[agent_implementation]
    impl ByteHooksAgent for ByteHooksAgentImpl {
        fn new(id: String) -> Self {
            Self { id }
        }
        fn echo(&self, message: String) -> String {
            message
        }
        async fn load_snapshot(
            bytes: Vec<u8>,
            _context: golem_rust::agentic::SnapshotRestoreContext,
        ) -> Result<Self, String> {
            Ok(Self {
                id: String::from_utf8(bytes).map_err(|e| e.to_string())?,
            })
        }
        async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
            Ok(self.id.as_bytes().to_vec())
        }
    }

    #[test]
    fn declared_snapshot_kind_reaches_the_agent_type() {
        use golem_rust::agentic::get_all_agent_types;
        use golem_rust::golem_agentic::golem::agent::common::SnapshotKind;

        let agent_types = get_all_agent_types();
        let snapshotting = |name: &str| {
            agent_types
                .iter()
                .find(|a| a.type_name == name)
                .unwrap_or_else(|| panic!("agent type {name} is not registered"))
                .snapshotting
        };

        assert!(matches!(
            snapshotting("AgentSnapshottingRuntimeImage"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::Periodic(5000000000),
                kind: Some(SnapshotKind::RuntimeImage),
            })
        ));
        assert!(matches!(
            snapshotting("AgentSnapshottingApplicationKind"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::EveryNInvocation(3),
                kind: Some(SnapshotKind::Application),
            })
        ));
        assert!(matches!(
            snapshotting("AgentSnapshottingHooksRuntimeImage"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::EveryNInvocation(2),
                kind: Some(SnapshotKind::RuntimeImage),
            })
        ));
        // Without a declared kind, serde state alone selects runtime images, and hooks
        // select application snapshots.
        assert!(matches!(
            snapshotting("AgentSnapshottingPeriodic"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::Periodic(5000000000),
                kind: Some(SnapshotKind::RuntimeImage),
            })
        ));
        assert!(matches!(
            snapshotting("MultipartIndexAgent"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::Default,
                kind: Some(SnapshotKind::Application),
            })
        ));
        assert!(matches!(
            snapshotting("ByteHooksAgent"),
            Snapshotting::Enabled(EnabledSnapshotting {
                trigger: SnapshottingConfig::Periodic(1000000000),
                kind: Some(SnapshotKind::Application),
            })
        ));
    }

    #[test]
    async fn runtime_image_agent_without_hooks_declines_save_and_load() {
        use golem_rust::agentic::{
            BaseAgent, Component, ResolvedAgent, install_agent_exports, register_initialized_agent,
        };
        use golem_rust::save_snapshot::exports::golem::api::save_snapshot::Guest;

        let expected = "agent type 'AgentSnapshottingRuntimeImage' has no snapshot hooks, so it can only have runtime image snapshots";
        let agent = AgentSnapshottingRuntimeImageImpl {
            _id: "image".to_string(),
        };
        assert_eq!(
            agent.save_snapshot_base().await.err().as_deref(),
            Some(expected)
        );
        let loaded = <AgentSnapshottingRuntimeImageImpl as AgentSnapshottingRuntimeImage>::__golem_auto_load_snapshot(b"{}");
        assert_eq!(loaded.err().as_deref(), Some(expected));

        // The save export declines with the error instead of trapping.
        install_agent_exports();
        register_initialized_agent(ResolvedAgent::new(Box::new(
            AgentSnapshottingRuntimeImageImpl {
                _id: "image".to_string(),
            },
        )));
        let saved = Component::save().await;
        *golem_rust::agentic::get_state().agent_instance.borrow_mut() = Default::default();
        assert_eq!(saved.err().as_deref(), Some(expected));
    }

    /// The kind chooses only what periodic snapshots hold: a runtime image agent type still saves
    /// and loads for a manual snapshot-based update, with its serde JSON codec or its hooks.
    #[test]
    async fn runtime_image_agent_saves_and_loads_with_serde_or_hooks() {
        use golem_rust::agentic::{SnapshotRestoreContext, with_agent_initiator};

        let restore = async |type_name: &str, snapshot: SnapshotData| {
            let agent_type = AgentTypeName(type_name.to_string());
            let context = SnapshotRestoreContext {
                agent_type: agent_type.0.clone(),
                parameters: wire_input(vec![SchemaValue::String("created".to_string())]),
                agent_id: golem_rust::AgentId::new(golem_rust::Uuid::nil()),
            };
            with_agent_initiator(
                |initiator| async move { initiator.restore(snapshot, context).await },
                &agent_type,
            )
            .await
        };

        // Serde state without hooks resolves to runtime images and keeps its JSON codec.
        AgentSnapshottingPeriodicImpl::__register_agent_type();
        let serde_agent = AgentSnapshottingPeriodicImpl {
            _id: "serde".to_string(),
        };
        let SnapshotData::Json(saved) = serde_agent.save_snapshot_base().await.unwrap() else {
            panic!("expected a JSON snapshot");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&saved).unwrap()["_id"],
            "serde"
        );
        let restored = restore("AgentSnapshottingPeriodic", SnapshotData::Json(saved))
            .await
            .unwrap();
        let SnapshotData::Json(resaved) = restored.agent.save_snapshot_base().await.unwrap() else {
            panic!("expected a JSON snapshot");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&resaved).unwrap()["_id"],
            "serde",
            "the JSON load restores the saved state"
        );

        // A declared runtime image kind with byte hooks saves and loads through the hooks.
        AgentSnapshottingHooksRuntimeImageImpl::__register_agent_type();
        let hooks_agent = AgentSnapshottingHooksRuntimeImageImpl {
            id: "hooks".to_string(),
        };
        let saved = hooks_agent.save_snapshot_base().await.unwrap();
        assert!(matches!(&saved, SnapshotData::Bytes(bytes) if bytes == b"hooks"));
        let restored = restore("AgentSnapshottingHooksRuntimeImage", saved)
            .await
            .unwrap();
        assert!(matches!(
            restored.agent.save_snapshot_base().await.unwrap(),
            SnapshotData::Bytes(bytes) if bytes == b"hooks"
        ));

        // A runtime image agent without hooks and without serde has nothing to restore from.
        AgentSnapshottingRuntimeImageImpl::__register_agent_type();
        let declined = restore(
            "AgentSnapshottingRuntimeImage",
            SnapshotData::Json(b"{}".to_vec()),
        )
        .await;
        assert_eq!(
            declined.err().as_deref(),
            Some(
                "agent type 'AgentSnapshottingRuntimeImage' has no snapshot hooks, so it can only have runtime image snapshots"
            )
        );
    }

    #[test]
    fn test_agent_snapshotting() {
        use golem_rust::agentic::get_all_agent_types;
        use golem_rust::golem_agentic::golem::agent::common::SnapshotKind;

        let agent_types = get_all_agent_types();

        let find_agent =
            |name: &str| -> Option<&AgentType> { agent_types.iter().find(|a| a.type_name == name) };

        if let Some(agent) = find_agent("AgentSnapshottingDefault") {
            assert!(
                matches!(agent.snapshotting, Snapshotting::Disabled),
                "Default should be Disabled"
            );
        }

        if let Some(agent) = find_agent("AgentSnapshottingDisabled") {
            assert!(
                matches!(agent.snapshotting, Snapshotting::Disabled),
                "Explicit disabled should be Disabled"
            );
        }

        if let Some(agent) = find_agent("AgentSnapshottingEnabled") {
            assert!(
                matches!(
                    agent.snapshotting,
                    Snapshotting::Enabled(EnabledSnapshotting {
                        trigger: SnapshottingConfig::Default,
                        kind: Some(SnapshotKind::RuntimeImage),
                    })
                ),
                "Enabled should use Default config"
            );
        }

        if let Some(agent) = find_agent("AgentSnapshottingPeriodic") {
            assert!(
                matches!(
                    agent.snapshotting,
                    Snapshotting::Enabled(EnabledSnapshotting {
                        trigger: SnapshottingConfig::Periodic(5000000000),
                        kind: Some(SnapshotKind::RuntimeImage),
                    })
                ),
                "Periodic should have correct duration"
            );
        }

        if let Some(agent) = find_agent("AgentSnapshottingEveryN") {
            assert!(
                matches!(
                    agent.snapshotting,
                    Snapshotting::Enabled(EnabledSnapshotting {
                        trigger: SnapshottingConfig::EveryNInvocation(10),
                        kind: Some(SnapshotKind::RuntimeImage),
                    })
                ),
                "EveryNInvocation should have correct count"
            );
        }
    }

    // -- Snapshot auto-serialization tests --

    static SERIALIZABLE_AGENT_CONSTRUCTIONS: AtomicUsize = AtomicUsize::new(0);
    static CUSTOM_SNAPSHOT_AGENT_CONSTRUCTIONS: AtomicUsize = AtomicUsize::new(0);
    static CUSTOM_SNAPSHOT_AGENT_RESTORATIONS: AtomicUsize = AtomicUsize::new(0);

    // Agent with serde derives but no custom snapshot methods:
    // should auto-serialize/deserialize via JSON
    #[agent_definition(snapshotting = "enabled", snapshot_kind = "application")]
    trait SerializableAgent {
        fn new(name: String) -> Self;
        fn get_name(&self) -> String;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct SerializableAgentImpl {
        name: String,
    }

    #[agent_implementation]
    impl SerializableAgent for SerializableAgentImpl {
        fn new(name: String) -> Self {
            SERIALIZABLE_AGENT_CONSTRUCTIONS.fetch_add(1, Ordering::SeqCst);
            Self { name }
        }
        fn get_name(&self) -> String {
            self.name.clone()
        }
    }

    // Agent without serde derives and no custom snapshot methods:
    // should return a runtime error when snapshot is attempted
    #[agent_definition]
    trait NonSerializableAgent {
        fn new(value: u32) -> Self;
        fn get_value(&self) -> u32;
    }

    #[derive(Debug)]
    struct NonSerializableAgentImpl {
        value: u32,
    }

    #[agent_implementation]
    impl NonSerializableAgent for NonSerializableAgentImpl {
        fn new(value: u32) -> Self {
            Self { value }
        }
        fn get_value(&self) -> u32 {
            self.value
        }
    }

    // Agent with custom snapshot methods:
    // should use the custom implementation
    #[agent_definition]
    trait CustomSnapshotAgent {
        fn new(data: String) -> Self;
        fn get_data(&self) -> String;
        fn get_constructor(&self) -> String;
    }

    struct CustomSnapshotAgentImpl {
        constructor: String,
        data: String,
    }

    #[agent_implementation]
    impl CustomSnapshotAgent for CustomSnapshotAgentImpl {
        fn new(data: String) -> Self {
            CUSTOM_SNAPSHOT_AGENT_CONSTRUCTIONS.fetch_add(1, Ordering::SeqCst);
            Self {
                constructor: data.clone(),
                data,
            }
        }
        fn get_data(&self) -> String {
            self.data.clone()
        }
        fn get_constructor(&self) -> String {
            self.constructor.clone()
        }

        async fn load_snapshot(
            bytes: Vec<u8>,
            context: golem_rust::agentic::SnapshotRestoreContext,
        ) -> Result<Self, String> {
            CUSTOM_SNAPSHOT_AGENT_RESTORATIONS.fetch_add(1, Ordering::SeqCst);
            let mut parameters = golem_rust::agentic::DirectAgentInput::new(context.parameters)
                .map_err(|e| e.to_string())?;
            let constructor = parameters.take::<String>().map_err(|e| e.to_string())?;
            parameters.finish().map_err(|e| e.to_string())?;
            Ok(Self {
                constructor,
                data: String::from_utf8(bytes).map_err(|e| e.to_string())?,
            })
        }

        async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
            Ok(self.data.as_bytes().to_vec())
        }
    }

    #[test]
    fn test_serializable_agent_auto_json_snapshot() {
        use golem_rust::agentic::snapshot_auto::SaveHelper;

        let agent = SerializableAgentImpl {
            name: "test-agent".to_string(),
        };

        // Save: should use JSON serialization (inherent method path)
        let helper = SaveHelper(&agent);
        let result = helper.snapshot_save();
        assert!(result.is_ok(), "Save should succeed for serializable agent");
        let SnapshotData::Json(snapshot) = result.unwrap() else {
            panic!("expected JSON");
        };
        let json_value: serde_json::Value = serde_json::from_slice(&snapshot).unwrap();
        assert_eq!(json_value["name"], "test-agent");

        let agent2 =
            <SerializableAgentImpl as SerializableAgent>::__golem_auto_load_snapshot(&snapshot)
                .unwrap();
        assert_eq!(agent2.name, "test-agent");
    }

    #[agent_definition(snapshotting = "enabled", snapshot_kind = "application")]
    trait CreatorAgent {
        fn new(name: String) -> Self;
        fn creator(&self) -> golem_rust::caller::PrincipalRef;
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct CreatorAgentImpl {
        creator: golem_rust::caller::PrincipalRef,
        approvers: Vec<golem_rust::caller::PrincipalRef>,
    }

    #[agent_implementation]
    impl CreatorAgent for CreatorAgentImpl {
        fn new(name: String) -> Self {
            Self {
                creator: golem_rust::caller::PrincipalRef::new("https://login.example/", name),
                approvers: vec![],
            }
        }
        fn creator(&self) -> golem_rust::caller::PrincipalRef {
            self.creator.clone()
        }
    }

    #[test]
    fn default_snapshot_saves_and_restores_a_principal_ref() {
        use golem_rust::agentic::snapshot_auto::SaveHelper;
        use golem_rust::caller::PrincipalRef;

        let creator = PrincipalRef::new("https://login.example/", "Subject-1");
        let approver = PrincipalRef::new("https://other.example/", "Subject-2");
        let agent = CreatorAgentImpl {
            creator: creator.clone(),
            approvers: vec![approver.clone()],
        };
        let SnapshotData::Json(snapshot) = SaveHelper(&agent).snapshot_save().unwrap() else {
            panic!("expected JSON");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&snapshot).unwrap(),
            serde_json::json!({
                "creator": { "issuer": "https://login.example/", "subject": "Subject-1" },
                "approvers": [{ "issuer": "https://other.example/", "subject": "Subject-2" }],
            })
        );

        let restored =
            <CreatorAgentImpl as CreatorAgent>::__golem_auto_load_snapshot(&snapshot).unwrap();
        assert!(restored.creator.equals(&creator));
        assert!(
            !restored
                .creator
                .equals(&PrincipalRef::new("https://login.example", "Subject-1"))
        );
        assert!(
            !restored
                .creator
                .equals(&PrincipalRef::new("https://login.example/", "subject-1"))
        );
        assert_eq!(restored.approvers, vec![approver]);
    }

    #[test]
    async fn test_auto_restore_factory_does_not_call_constructor_and_can_save() {
        use golem_rust::agentic::{SnapshotRestoreContext, with_agent_initiator};

        SerializableAgentImpl::__register_agent_type();
        let agent_type = AgentTypeName("SerializableAgent".to_string());
        SERIALIZABLE_AGENT_CONSTRUCTIONS.store(0, Ordering::SeqCst);

        let initialized = with_agent_initiator(
            |initiator| async move {
                initiator
                    .initiate(
                        wire_input(vec![SchemaValue::String("created".to_string())]),
                        InvocationContext::anonymous(),
                    )
                    .await
            },
            &agent_type,
        )
        .await
        .unwrap();
        assert_eq!(SERIALIZABLE_AGENT_CONSTRUCTIONS.load(Ordering::SeqCst), 1);
        drop(initialized);

        SERIALIZABLE_AGENT_CONSTRUCTIONS.store(0, Ordering::SeqCst);
        let context = SnapshotRestoreContext {
            agent_type: agent_type.0.clone(),
            parameters: wire_input(vec![SchemaValue::String("created".to_string())]),
            agent_id: golem_rust::AgentId::new(golem_rust::Uuid::nil()),
        };
        let restored = with_agent_initiator(
            |initiator| async move {
                initiator
                    .restore(
                        SnapshotData::Json(br#"{"name":"restored"}"#.to_vec()),
                        context,
                    )
                    .await
            },
            &agent_type,
        )
        .await
        .unwrap();

        assert_eq!(SERIALIZABLE_AGENT_CONSTRUCTIONS.load(Ordering::SeqCst), 0);
        let saved = restored.agent.save_snapshot_base().await.unwrap();
        let SnapshotData::Json(saved) = saved else {
            panic!("expected JSON");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&saved).unwrap()["name"],
            "restored"
        );
    }

    #[test]
    fn test_non_serializable_agent_snapshot_returns_error() {
        use golem_rust::agentic::snapshot_auto::{SaveHelper, SnapshotSaveFallback};

        let agent = NonSerializableAgentImpl { value: 42 };

        // Save: should return error (fallback trait path)
        let helper = SaveHelper(&agent);
        let result = helper.snapshot_save();
        assert!(
            result.is_err(),
            "Save should fail for non-serializable agent"
        );
        assert!(result.unwrap_err().contains("not implemented"));

        let load_result =
            <NonSerializableAgentImpl as NonSerializableAgent>::__golem_auto_load_snapshot(b"{}");
        assert_eq!(load_result.unwrap_err(), "snapshotting is disabled");
    }

    #[test]
    async fn test_custom_snapshot_agent_uses_custom_methods() {
        use golem_rust::agentic::{
            BaseAgent, SnapshotRestoreContext, get_resolved_agent, with_agent_initiator,
        };
        use golem_rust::schema::wit::direct;

        let agent = CustomSnapshotAgentImpl {
            constructor: "hello".to_string(),
            data: "hello-world".to_string(),
        };

        // save_snapshot_base should use the custom method and return octet-stream
        let save_result = agent.save_snapshot_base().await;
        assert!(save_result.is_ok());
        let SnapshotData::Bytes(snapshot) = save_result.unwrap() else {
            panic!("expected bytes");
        };
        assert_eq!(snapshot, b"hello-world");

        CustomSnapshotAgentImpl::__register_agent_type();
        CUSTOM_SNAPSHOT_AGENT_CONSTRUCTIONS.store(0, Ordering::SeqCst);
        CUSTOM_SNAPSHOT_AGENT_RESTORATIONS.store(0, Ordering::SeqCst);
        let agent_type = AgentTypeName("CustomSnapshotAgent".to_string());
        let context = || SnapshotRestoreContext {
            agent_type: agent_type.0.clone(),
            parameters: wire_input(vec![SchemaValue::String("original".to_string())]),
            agent_id: golem_rust::AgentId::new(golem_rust::Uuid::nil()),
        };

        let failed_context = context();
        let context = context();
        let failed = with_agent_initiator(
            |initiator| async move {
                initiator
                    .restore(SnapshotData::Bytes(vec![0xff]), failed_context)
                    .await
            },
            &agent_type,
        )
        .await;
        assert!(failed.is_err());
        assert!(get_resolved_agent().is_none());
        assert_eq!(
            CUSTOM_SNAPSHOT_AGENT_CONSTRUCTIONS.load(Ordering::SeqCst),
            0
        );

        let restored = with_agent_initiator(
            |initiator| async move {
                initiator
                    .restore(SnapshotData::Bytes(b"new-data".to_vec()), context)
                    .await
            },
            &agent_type,
        )
        .await
        .unwrap();
        assert_eq!(
            CUSTOM_SNAPSHOT_AGENT_CONSTRUCTIONS.load(Ordering::SeqCst),
            0
        );
        assert_eq!(CUSTOM_SNAPSHOT_AGENT_RESTORATIONS.load(Ordering::SeqCst), 2);
        let saved = restored.agent.save_snapshot_base().await.unwrap();
        let SnapshotData::Bytes(saved) = saved else {
            panic!("expected bytes");
        };
        assert_eq!(saved, b"new-data");

        #[derive(IntoWire)]
        struct NoArguments {}
        let constructor = restored
            .agent
            .invoke(
                "get_constructor".to_string(),
                direct::encode(&NoArguments {}).unwrap(),
                InvocationContext::anonymous(),
            )
            .await
            .unwrap();
        assert_eq!(
            direct::decode::<String>(constructor.value.unwrap()).unwrap(),
            "original"
        );
    }

    #[test]
    fn test_agent_config_entries() {
        ConfigAgentImpl::__register_agent_type();
        let agent_name = AgentTypeName("ConfigAgent".to_string());
        let agent =
            golem_rust::agentic::get_agent_type_by_name(&agent_name).expect("Agent type not found");

        assert!(
            agent
                .config
                .iter()
                .all(|entry| entry.default_value.is_none())
        );
        let config = <ConfigAgentConfig as golem_rust::agentic::ConfigSchema>::describe_config(&[]);
        assert!(config.iter().all(|entry| entry.default_value.is_none()));
        assert_eq!(
            config.iter().map(|entry| &entry.path).collect::<Vec<_>>(),
            agent
                .config
                .iter()
                .map(|entry| &entry.path)
                .collect::<Vec<_>>()
        );

        fn project_for_comparison(
            schema: &golem_rust::schema::wit::wire::SchemaGraph,
            value: AgentConfigDeclaration,
        ) -> (AgentConfigSource, Vec<String>, String) {
            let body = &schema.type_nodes[value.value_type as usize].body;
            let body = match body {
                golem_rust::schema::wit::wire::SchemaTypeBody::SecretType(spec) => {
                    format!("Secret({:?})", schema.type_nodes[spec.inner as usize].body)
                }
                other => format!("{other:?}"),
            };

            (value.source, value.path, body)
        }

        assert_eq!(
            agent
                .config
                .into_iter()
                .map(|entry| project_for_comparison(&agent.schema, entry))
                .collect::<Vec<_>>(),
            vec![
                (
                    AgentConfigSource::Local,
                    vec!["url".to_string()],
                    "SchemaTypeBody::StringType".to_string()
                ),
                (
                    AgentConfigSource::Local,
                    vec!["port".to_string()],
                    "SchemaTypeBody::U32Type(None)".to_string()
                ),
                (
                    AgentConfigSource::Local,
                    vec!["nested".to_string(), "foo".to_string(),],
                    "SchemaTypeBody::StringType".to_string()
                ),
                (
                    AgentConfigSource::Local,
                    vec!["nested".to_string(), "bar".to_string(),],
                    "SchemaTypeBody::S32Type(None)".to_string()
                ),
                (
                    AgentConfigSource::Secret,
                    vec!["nested".to_string(), "nestedSecret".to_string(),],
                    "Secret(SchemaTypeBody::BoolType)".to_string()
                ),
                (
                    AgentConfigSource::Secret,
                    vec!["apiKey".to_string()],
                    "Secret(SchemaTypeBody::StringType)".to_string()
                )
            ]
        );
    }

    #[test]
    fn test_agent_config_defaults_survive_reflection() {
        use golem_rust::agentic::{
            ExtendedAgentType, get_agent_type_by_name, get_enriched_agent_type_by_name,
            register_agent_type,
        };
        use golem_rust::schema::SchemaValue;
        use golem_rust::schema::wit::direct::WireSchemaBuilder;

        #[derive(IntoSchema, WireSchema)]
        struct Settings {
            retry_limit: u32,
        }

        ConfigAgentImpl::__register_agent_type();
        let mut wire = get_agent_type_by_name(&AgentTypeName("ConfigAgent".to_string())).unwrap();
        let mut builder = WireSchemaBuilder::default();
        let value_type = <Option<Settings> as WireSchema>::append_schema(&mut builder);
        wire.schema = builder.finish(value_type);
        let defaults = [
            None,
            Some(SchemaValue::Option { inner: None }),
            Some(SchemaValue::Option {
                inner: Some(Box::new(SchemaValue::Record {
                    fields: vec![SchemaValue::U32(7)],
                })),
            }),
        ];
        let paths: Vec<Vec<String>> = ["NoDefault", "explicit-null", "code_default"]
            .into_iter()
            .map(|name| vec!["Exact.Path".to_string(), name.to_string()])
            .collect();
        wire.config = paths
            .iter()
            .zip(&defaults)
            .map(|(path, default_value)| AgentConfigDeclaration {
                source: AgentConfigSource::Local,
                path: path.clone(),
                value_type,
                default_value: default_value
                    .as_ref()
                    .map(|value| golem_rust::schema::wit::encode_value(value).unwrap()),
            })
            .collect();

        let extended = ExtendedAgentType::from_agent_type(wire).unwrap();
        for ((entry, path), default) in extended.config.iter().zip(&paths).zip(&defaults) {
            assert_eq!(&entry.path, path);
            assert_eq!(&entry.default_value, default);
            assert!(matches!(entry.source, AgentConfigSource::Local));
            assert!(!entry.value_type.defs.is_empty());
        }

        let name = AgentTypeName("RawConfigDefaults".to_string());
        register_agent_type(AgentTypeName(name.0.clone()), extended.clone());
        let reflected_wire = get_agent_type_by_name(&name).unwrap();
        for ((entry, path), default) in reflected_wire.config.into_iter().zip(&paths).zip(&defaults)
        {
            assert_eq!(&entry.path, path);
            assert_eq!(
                entry
                    .default_value
                    .map(|value| golem_rust::schema::wit::decode_value(value).unwrap())
                    .as_ref(),
                default.as_ref()
            );
        }
        let reflected = get_enriched_agent_type_by_name(&name).unwrap();
        for (entry, original) in reflected.config.iter().zip(&extended.config) {
            assert_eq!(entry.default_value, original.default_value);
            assert_eq!(entry.value_type, original.value_type);
        }
        for (index, expected) in [None, Some(Settings { retry_limit: 7 })].iter().enumerate() {
            let entry = &reflected.config[index + 1];
            assert_eq!(entry.default_value.as_ref().unwrap(), &expected.to_value());
        }
    }

    // --- Read-only marker tests ---

    #[agent_definition(serial = true)]
    trait ReadOnlyAgent {
        fn new(name: String) -> Self;

        #[read_only]
        fn get_value(&self) -> u32;

        #[read_only(cache = "no_cache")]
        fn get_value_no_cache(&self) -> u32;

        #[read_only(cache = "until_write")]
        fn get_value_explicit_until_write(&self) -> u32;

        #[read_only(cache = "ttl", ttl = "30s")]
        fn get_value_ttl(&self) -> u32;

        #[read_only]
        fn get_for_user(&self, _ctx: InvocationContext) -> u32;

        fn increment(&mut self) -> u32;
    }

    struct ReadOnlyAgentImpl {}

    #[agent_implementation]
    impl ReadOnlyAgent for ReadOnlyAgentImpl {
        fn new(_name: String) -> Self {
            ReadOnlyAgentImpl {}
        }
        fn get_value(&self) -> u32 {
            0
        }
        fn get_value_no_cache(&self) -> u32 {
            0
        }
        fn get_value_explicit_until_write(&self) -> u32 {
            0
        }
        fn get_value_ttl(&self) -> u32 {
            0
        }
        fn get_for_user(&self, _ctx: InvocationContext) -> u32 {
            0
        }
        fn increment(&mut self) -> u32 {
            1
        }
    }

    #[test]
    fn test_read_only_marker() {
        use golem_rust::golem_agentic::golem::agent::common::InputSchema;
        ReadOnlyAgentImpl::__register_agent_type();
        let agent_name = AgentTypeName("ReadOnlyAgent".to_string());
        let agent =
            golem_rust::agentic::get_agent_type_by_name(&agent_name).expect("Agent type not found");

        let find = |name: &str| {
            agent
                .methods
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("method `{}` not found", name))
        };

        let m_default = find("get_value");
        let m_no_cache = find("get_value_no_cache");
        let m_explicit_until_write = find("get_value_explicit_until_write");
        let m_ttl = find("get_value_ttl");
        let m_context = find("get_for_user");
        let m_increment = find("increment");

        let ro_default = m_default.read_only.as_ref().expect("read_only expected");
        assert!(matches!(ro_default.cache_policy, CachePolicy::UntilWrite));

        let ro_no_cache = m_no_cache.read_only.as_ref().expect("read_only expected");
        assert!(matches!(ro_no_cache.cache_policy, CachePolicy::NoCache));

        let ro_explicit_until_write = m_explicit_until_write
            .read_only
            .as_ref()
            .expect("read_only expected");
        assert!(matches!(
            ro_explicit_until_write.cache_policy,
            CachePolicy::UntilWrite
        ));

        let ro_ttl = m_ttl.read_only.as_ref().expect("read_only expected");
        match ro_ttl.cache_policy {
            CachePolicy::Ttl(nanos) => assert_eq!(nanos, 30_000_000_000),
            _ => panic!("expected Ttl policy"),
        }

        let ro_context = m_context.read_only.as_ref().expect("read_only expected");
        assert!(matches!(ro_context.cache_policy, CachePolicy::UntilWrite));
        let InputSchema::Parameters(context_fields) = &m_context.input_schema;
        assert!(
            context_fields.is_empty(),
            "an InvocationContext parameter is not part of the input schema"
        );

        assert!(
            m_increment.read_only.is_none(),
            "non-read-only method should have read_only = None"
        );
    }

    // --- Schema::from_schema_value roundtrip tests ---
    // These verify that Schema decodes schema-native component model values directly.

    #[test]
    fn test_from_schema_value_roundtrip_string() {
        let original = "hello world".to_string();
        let value = schema_value(original.clone());
        let recovered = decode_schema_value::<String>(value);
        assert_eq!(recovered, original);
    }

    #[test]
    fn test_from_schema_value_roundtrip_u64() {
        let original: u64 = 123456789;
        let value = schema_value(original);
        let recovered = decode_schema_value::<u64>(value);
        assert_eq!(recovered, original);
    }

    #[test]
    fn test_from_schema_value_roundtrip_bool() {
        for original in [true, false] {
            let value = schema_value(original);
            let recovered = decode_schema_value::<bool>(value);
            assert_eq!(recovered, original);
        }
    }

    #[test]
    fn test_from_schema_value_roundtrip_option() {
        let some_val: Option<u32> = Some(42);
        let value = schema_value(some_val);
        let recovered = decode_schema_value::<Option<u32>>(value);
        assert_eq!(recovered, Some(42));

        let none_val: Option<u32> = None;
        let value = schema_value(none_val);
        let recovered = decode_schema_value::<Option<u32>>(value);
        assert_eq!(recovered, None);
    }

    #[test]
    fn test_from_schema_value_roundtrip_vec() {
        let original = vec![1u32, 2, 3, 4, 5];
        let value = schema_value(original.clone());
        let recovered = decode_schema_value::<Vec<u32>>(value);
        assert_eq!(recovered, original);
    }

    #[derive(IntoSchema, FromSchema, PartialEq, Debug, Clone)]
    struct TestStruct {
        name: String,
        age: u32,
        active: bool,
        score: f64,
        tags: Vec<String>,
    }

    #[test]
    fn test_from_schema_value_roundtrip_struct() {
        let original = TestStruct {
            name: "test user".to_string(),
            age: 42,
            active: true,
            score: 99.5,
            tags: vec!["a".to_string(), "b".to_string()],
        };
        let value = schema_value(original.clone());
        let recovered = decode_schema_value::<TestStruct>(value);
        assert_eq!(recovered, original);
    }

    #[derive(IntoSchema, FromSchema, PartialEq, Debug, Clone)]
    struct NestedInner {
        x: String,
        y: u32,
    }

    #[derive(IntoSchema, FromSchema, PartialEq, Debug, Clone)]
    struct NestedOuter {
        id: u64,
        items: Vec<NestedInner>,
        label: Option<String>,
    }

    #[test]
    fn test_from_schema_value_roundtrip_nested_struct() {
        let original = NestedOuter {
            id: 999,
            items: vec![
                NestedInner {
                    x: "first".to_string(),
                    y: 1,
                },
                NestedInner {
                    x: "second".to_string(),
                    y: 2,
                },
            ],
            label: Some("nested test".to_string()),
        };
        let value = schema_value(original.clone());
        let recovered = decode_schema_value::<NestedOuter>(value);
        assert_eq!(recovered, original);
    }

    #[derive(IntoSchema, FromSchema, PartialEq, Debug, Clone)]
    enum TestEnum {
        A,
        B(u32),
        C { name: String, value: bool },
    }

    #[test]
    fn test_from_schema_value_roundtrip_enum() {
        for original in [
            TestEnum::A,
            TestEnum::B(42),
            TestEnum::C {
                name: "test".to_string(),
                value: true,
            },
        ] {
            let value = schema_value(original.clone());
            let recovered = decode_schema_value::<TestEnum>(value);
            assert_eq!(recovered, original);
        }
    }

    #[test]
    fn test_from_schema_value_roundtrip_result() {
        let ok_val: Result<String, u32> = Ok("success".to_string());
        let value = schema_value(ok_val.clone());
        let recovered = decode_schema_value::<Result<String, u32>>(value);
        assert_eq!(recovered, ok_val);

        let err_val: Result<String, u32> = Err(404);
        let value = schema_value(err_val.clone());
        let recovered = decode_schema_value::<Result<String, u32>>(value);
        assert_eq!(recovered, err_val);
    }

    #[test]
    fn output_schema_value_is_not_record_wrapped_for_single_return() {
        let value = schema_value("hello".to_string());

        assert_eq!(value, SchemaValue::String("hello".to_string()));

        let recovered = decode_schema_value::<String>(value);
        assert_eq!(recovered, "hello");
    }

    #[test]
    fn unstructured_inline_values_use_schema_native_payloads() {
        let text = UnstructuredText::from_inline("hallo", MyLang::German)
            .to_schema_value()
            .unwrap();
        match text {
            SchemaValue::Variant(VariantValuePayload { case: 0, payload }) => {
                assert_eq!(
                    *payload.expect("inline text payload"),
                    SchemaValue::Text(golem_rust::schema::TextValuePayload {
                        text: "hallo".to_string(),
                        language: Some("de".to_string()),
                    })
                );
            }
            other => panic!("expected inline text variant, got {other:?}"),
        }

        let binary = UnstructuredBinary::from_inline(vec![1, 2, 3], MyMimeType::PngImage)
            .to_schema_value()
            .unwrap();
        match binary {
            SchemaValue::Variant(VariantValuePayload { case: 0, payload }) => {
                assert_eq!(
                    *payload.expect("inline binary payload"),
                    SchemaValue::Binary(golem_rust::schema::BinaryValuePayload {
                        bytes: vec![1, 2, 3],
                        mime_type: Some("image/png".to_string()),
                    })
                );
            }
            other => panic!("expected inline binary variant, got {other:?}"),
        }
    }

    #[test]
    fn unstructured_url_values_decode_using_expected_schema() {
        let text_value = UnstructuredText::from_url_any("https://example.com/text.txt")
            .to_schema_value()
            .unwrap();
        let recovered = UnstructuredText::<golem_rust::agentic::AnyLanguage>::from_schema_value(
            text_value,
            UnstructuredText::<golem_rust::agentic::AnyLanguage>::get_type(),
        )
        .unwrap();
        assert!(matches!(
            recovered,
            UnstructuredText::Url(url) if url == "https://example.com/text.txt"
        ));

        let binary_value = UnstructuredBinary::<String>::from_url("https://example.com/image.png")
            .to_schema_value()
            .unwrap();
        let recovered = UnstructuredBinary::<String>::from_schema_value(
            binary_value,
            UnstructuredBinary::<String>::get_type(),
        )
        .unwrap();
        assert!(matches!(
            recovered,
            UnstructuredBinary::Url(url) if url == "https://example.com/image.png"
        ));
    }

    #[test]
    fn unstructured_text_rejects_unknown_language_payload() {
        let value = SchemaValue::Variant(VariantValuePayload {
            case: 0,
            payload: Some(Box::new(SchemaValue::Text(
                golem_rust::schema::TextValuePayload {
                    text: "bonjour".to_string(),
                    language: Some("fr".to_string()),
                },
            ))),
        });

        let err = UnstructuredText::<MyLang>::from_schema_value(
            value,
            UnstructuredText::<MyLang>::get_type(),
        )
        .unwrap_err();
        assert!(err.contains("Language code 'fr' is not allowed"));
    }

    #[agent_definition]
    trait RawResponseAgent {
        fn new(id: String) -> Self;

        fn binary(&self, input: UnstructuredBinary<MyMimeType>) -> UnstructuredBinary<MyMimeType>;
        fn optional_binary(
            &self,
            input: Option<UnstructuredBinary<MyMimeType>>,
        ) -> Option<UnstructuredBinary<MyMimeType>>;
        fn fallible_binary(
            &self,
            input: Result<UnstructuredBinary<MyMimeType>, String>,
        ) -> Result<UnstructuredBinary<MyMimeType>, String>;
        fn fallible_optional_binary(
            &self,
            input: Result<Option<UnstructuredBinary<MyMimeType>>, String>,
        ) -> Result<Option<UnstructuredBinary<MyMimeType>>, String>;

        fn text(&self, input: UnstructuredText<MyLang>) -> UnstructuredText<MyLang>;
        fn optional_text(&self, input: Option<UnstructuredText>) -> Option<UnstructuredText>;
        fn fallible_text(
            &self,
            input: Result<UnstructuredText<MyLang>, String>,
        ) -> Result<UnstructuredText<MyLang>, String>;
        fn fallible_optional_text(
            &self,
            input: Result<Option<UnstructuredText>, String>,
        ) -> Result<Option<UnstructuredText>, String>;
    }

    struct RawResponseAgentImpl;

    #[agent_implementation]
    impl RawResponseAgent for RawResponseAgentImpl {
        fn new(_id: String) -> Self {
            RawResponseAgentImpl
        }

        fn binary(&self, input: UnstructuredBinary<MyMimeType>) -> UnstructuredBinary<MyMimeType> {
            input
        }

        fn optional_binary(
            &self,
            input: Option<UnstructuredBinary<MyMimeType>>,
        ) -> Option<UnstructuredBinary<MyMimeType>> {
            input
        }

        fn fallible_binary(
            &self,
            input: Result<UnstructuredBinary<MyMimeType>, String>,
        ) -> Result<UnstructuredBinary<MyMimeType>, String> {
            input
        }

        fn fallible_optional_binary(
            &self,
            input: Result<Option<UnstructuredBinary<MyMimeType>>, String>,
        ) -> Result<Option<UnstructuredBinary<MyMimeType>>, String> {
            input
        }

        fn text(&self, input: UnstructuredText<MyLang>) -> UnstructuredText<MyLang> {
            input
        }

        fn optional_text(&self, input: Option<UnstructuredText>) -> Option<UnstructuredText> {
            input
        }

        fn fallible_text(
            &self,
            input: Result<UnstructuredText<MyLang>, String>,
        ) -> Result<UnstructuredText<MyLang>, String> {
            input
        }

        fn fallible_optional_text(
            &self,
            input: Result<Option<UnstructuredText>, String>,
        ) -> Result<Option<UnstructuredText>, String> {
            input
        }
    }

    #[allow(dead_code)]
    #[golem_rust::agent_client]
    trait RawResponseApi {
        fn binary(&self, input: UnstructuredBinary<MyMimeType>) -> UnstructuredBinary<MyMimeType>;
        fn optional_binary(
            &self,
            input: Option<UnstructuredBinary<MyMimeType>>,
        ) -> Option<UnstructuredBinary<MyMimeType>>;
        fn fallible_binary(
            &self,
            input: Result<UnstructuredBinary<MyMimeType>, String>,
        ) -> Result<UnstructuredBinary<MyMimeType>, String>;
        fn fallible_optional_binary(
            &self,
            input: Result<Option<UnstructuredBinary<MyMimeType>>, String>,
        ) -> Result<Option<UnstructuredBinary<MyMimeType>>, String>;

        fn text(&self, input: UnstructuredText<MyLang>) -> UnstructuredText<MyLang>;
        fn optional_text(&self, input: Option<UnstructuredText>) -> Option<UnstructuredText>;
        fn fallible_text(
            &self,
            input: Result<UnstructuredText<MyLang>, String>,
        ) -> Result<UnstructuredText<MyLang>, String>;
        fn fallible_optional_text(
            &self,
            input: Result<Option<UnstructuredText>, String>,
        ) -> Result<Option<UnstructuredText>, String>;
    }

    #[allow(dead_code)]
    #[golem_rust::agent_client(type_name = "RawResponseAgent")]
    trait CompleteRawResponseApi {
        fn new(id: String) -> Self;

        fn binary(&self, input: UnstructuredBinary<MyMimeType>) -> UnstructuredBinary<MyMimeType>;
        fn optional_binary(
            &self,
            input: Option<UnstructuredBinary<MyMimeType>>,
        ) -> Option<UnstructuredBinary<MyMimeType>>;
        fn fallible_binary(
            &self,
            input: Result<UnstructuredBinary<MyMimeType>, String>,
        ) -> Result<UnstructuredBinary<MyMimeType>, String>;
        fn fallible_optional_binary(
            &self,
            input: Result<Option<UnstructuredBinary<MyMimeType>>, String>,
        ) -> Result<Option<UnstructuredBinary<MyMimeType>>, String>;

        fn text(&self, input: UnstructuredText<MyLang>) -> UnstructuredText<MyLang>;
        fn optional_text(&self, input: Option<UnstructuredText>) -> Option<UnstructuredText>;
        fn fallible_text(
            &self,
            input: Result<UnstructuredText<MyLang>, String>,
        ) -> Result<UnstructuredText<MyLang>, String>;
        fn fallible_optional_text(
            &self,
            input: Result<Option<UnstructuredText>, String>,
        ) -> Result<Option<UnstructuredText>, String>;
    }

    fn raw_leaf(ty: &SchemaType) -> &SchemaType {
        match ty {
            SchemaType::Option { inner, .. } => raw_leaf(inner),
            SchemaType::Result { spec, .. } => {
                raw_leaf(spec.ok.as_deref().expect("result ok payload"))
            }
            other => other,
        }
    }

    fn assert_raw_schema_on_both_paths<T: IntoSchema + FromSchema + WireSchema>(
        expected_leaf: &SchemaType,
    ) {
        use golem_rust::schema::wit::{decode_graph, direct};

        let name = std::any::type_name::<T>();
        let model = golem_rust::schema::try_into_schema_graph::<T>().unwrap();
        assert_eq!(
            decode_graph(&direct::schema::<T>()).unwrap(),
            model,
            "{name}"
        );
        assert_eq!(
            <T as Schema>::get_type().get_schema_graph().unwrap(),
            model,
            "{name}"
        );
        assert!(model.defs.is_empty(), "{name}");
        assert_eq!(raw_leaf(&model.root), expected_leaf, "{name}");
    }

    fn restrictions(all: &[&str]) -> Option<Vec<String>> {
        (!all.is_empty()).then(|| all.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn raw_unstructured_schemas_are_identical_on_model_and_wire_paths() {
        use golem_rust::agentic::unstructured_text_schema_type;
        use golem_rust::agentic::{AnyLanguage, unstructured_binary_schema_type};

        let binary = unstructured_binary_schema_type(restrictions(
            <MyMimeType as golem_rust::agentic::AllowedMimeTypes>::all(),
        ));
        assert_eq!(
            binary.metadata().role,
            Some(golem_rust::schema::Role::UnstructuredBinary)
        );
        assert_raw_schema_on_both_paths::<UnstructuredBinary<MyMimeType>>(&binary);
        assert_raw_schema_on_both_paths::<Option<UnstructuredBinary<MyMimeType>>>(&binary);
        assert_raw_schema_on_both_paths::<Result<UnstructuredBinary<MyMimeType>, String>>(&binary);
        assert_raw_schema_on_both_paths::<Result<Option<UnstructuredBinary<MyMimeType>>, String>>(
            &binary,
        );

        let any_binary = unstructured_binary_schema_type(None);
        assert_raw_schema_on_both_paths::<UnstructuredBinary<String>>(&any_binary);
        assert_raw_schema_on_both_paths::<Result<Option<UnstructuredBinary<String>>, String>>(
            &any_binary,
        );

        let text = unstructured_text_schema_type(restrictions(
            <MyLang as golem_rust::agentic::AllowedLanguages>::all(),
        ));
        assert_eq!(
            text.metadata().role,
            Some(golem_rust::schema::Role::UnstructuredText)
        );
        assert_raw_schema_on_both_paths::<UnstructuredText<MyLang>>(&text);
        assert_raw_schema_on_both_paths::<Option<UnstructuredText<MyLang>>>(&text);
        assert_raw_schema_on_both_paths::<Result<UnstructuredText<MyLang>, String>>(&text);
        assert_raw_schema_on_both_paths::<Result<Option<UnstructuredText<MyLang>>, String>>(&text);

        let any_text = unstructured_text_schema_type(None);
        assert_raw_schema_on_both_paths::<UnstructuredText<AnyLanguage>>(&any_text);
        assert_raw_schema_on_both_paths::<Option<UnstructuredText>>(&any_text);
        assert_raw_schema_on_both_paths::<Result<Option<UnstructuredText>, String>>(&any_text);
    }

    #[test]
    fn raw_unstructured_agent_definition_schemas_match_agent_client_schemas() {
        use golem_rust::golem_agentic::golem::agent::common::{InputSchema, OutputSchema};
        use golem_rust::schema::wit::GraphDecoder;

        fn model_root<T: IntoSchema>() -> SchemaType {
            golem_rust::schema::try_into_schema_graph::<T>()
                .unwrap()
                .root
        }

        let expected = [
            ("binary", model_root::<UnstructuredBinary<MyMimeType>>()),
            (
                "optional_binary",
                model_root::<Option<UnstructuredBinary<MyMimeType>>>(),
            ),
            (
                "fallible_binary",
                model_root::<Result<UnstructuredBinary<MyMimeType>, String>>(),
            ),
            (
                "fallible_optional_binary",
                model_root::<Result<Option<UnstructuredBinary<MyMimeType>>, String>>(),
            ),
            ("text", model_root::<UnstructuredText<MyLang>>()),
            ("optional_text", model_root::<Option<UnstructuredText>>()),
            (
                "fallible_text",
                model_root::<Result<UnstructuredText<MyLang>, String>>(),
            ),
            (
                "fallible_optional_text",
                model_root::<Result<Option<UnstructuredText>, String>>(),
            ),
        ];

        let descriptor = golem_rust::agentic::get_agent_type_by_name(&AgentTypeName(
            "RawResponseAgent".to_string(),
        ))
        .expect("RawResponseAgent is registered");
        let decoder = GraphDecoder::new(&descriptor.schema).unwrap();
        for (name, root) in expected {
            let method = descriptor
                .methods
                .iter()
                .find(|method| method.name == name)
                .unwrap_or_else(|| panic!("missing method {name}"));
            let OutputSchema::Single(output) = method.output_schema else {
                panic!("{name} must have a single output");
            };
            assert_eq!(
                decoder.decode_type_at(output).unwrap(),
                root,
                "{name} output"
            );
            let InputSchema::Parameters(fields) = &method.input_schema;
            assert_eq!(fields.len(), 1, "{name} input");
            assert_eq!(
                decoder.decode_type_at(fields[0].schema).unwrap(),
                root,
                "{name} input"
            );
        }

        RawResponseApiClient::client_definition()
            .expect("method-only agent_client accepts raw unstructured types");
    }

    fn assert_raw_value_on_both_paths<T>(value: T)
    where
        T: IntoSchema + FromSchema + IntoWire + FromWire + WireSchema,
    {
        use golem_rust::schema::wit::direct;

        let name = std::any::type_name::<T>();
        let model = value.to_value();
        golem_rust::SchemaRef::new(golem_rust::schema::try_into_schema_graph::<T>().unwrap())
            .validate_value(&model)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));

        assert_eq!(
            golem_rust::decode_schema_value(direct::encode(&value).unwrap()).unwrap(),
            model,
            "{name}"
        );
        assert_eq!(
            direct::decode::<T>(golem_rust::encode_schema_value(&model).unwrap())
                .unwrap()
                .to_value(),
            model,
            "{name}"
        );
        assert_eq!(T::from_value(&model).unwrap().to_value(), model, "{name}");
        assert_eq!(
            direct::decode::<T>(direct::encode(&value).unwrap())
                .unwrap()
                .to_value(),
            model,
            "{name}"
        );
        assert_eq!(
            <T as Schema>::from_schema_value(model.clone(), T::get_type())
                .unwrap()
                .to_value(),
            model,
            "{name}"
        );
    }

    #[test]
    fn raw_unstructured_values_round_trip_on_model_and_wire_paths() {
        use golem_rust::agentic::AnyLanguage;

        let png = || UnstructuredBinary::from_inline(vec![0, 255, 7], MyMimeType::PngImage);
        let binary_url = || UnstructuredBinary::<MyMimeType>::from_url("https://example.com/b");
        assert_raw_value_on_both_paths(png());
        assert_raw_value_on_both_paths(binary_url());
        assert_raw_value_on_both_paths(Some(png()));
        assert_raw_value_on_both_paths(Some(binary_url()));
        assert_raw_value_on_both_paths(None::<UnstructuredBinary<MyMimeType>>);
        assert_raw_value_on_both_paths(Ok::<_, String>(png()));
        assert_raw_value_on_both_paths(Ok::<_, String>(binary_url()));
        assert_raw_value_on_both_paths(Err::<UnstructuredBinary<MyMimeType>, _>(
            "boom".to_string(),
        ));
        assert_raw_value_on_both_paths(Ok::<_, String>(Some(png())));
        assert_raw_value_on_both_paths(Ok::<_, String>(Some(binary_url())));
        assert_raw_value_on_both_paths(Ok::<_, String>(None::<UnstructuredBinary<MyMimeType>>));
        assert_raw_value_on_both_paths(Err::<Option<UnstructuredBinary<MyMimeType>>, _>(
            "boom".to_string(),
        ));
        assert_raw_value_on_both_paths(Ok::<_, String>(Some(UnstructuredBinary::from_inline(
            vec![1],
            "application/x-test".to_string(),
        ))));

        let german = || UnstructuredText::from_inline("Grüße", MyLang::German);
        let text_url = || UnstructuredText::<MyLang>::Url("https://example.com/t".to_string());
        assert_raw_value_on_both_paths(german());
        assert_raw_value_on_both_paths(text_url());
        assert_raw_value_on_both_paths(Some(german()));
        assert_raw_value_on_both_paths(None::<UnstructuredText<MyLang>>);
        assert_raw_value_on_both_paths(Ok::<_, String>(german()));
        assert_raw_value_on_both_paths(Err::<UnstructuredText<MyLang>, _>("boom".to_string()));
        assert_raw_value_on_both_paths(Ok::<_, String>(Some(text_url())));
        assert_raw_value_on_both_paths(Ok::<_, String>(None::<UnstructuredText<MyLang>>));
        assert_raw_value_on_both_paths(Ok::<_, String>(Some(UnstructuredText::from_inline_any(
            "no language",
        ))));
        assert_raw_value_on_both_paths(Some(UnstructuredText::from_inline(
            "bonjour",
            AnyLanguage::new("fr"),
        )));
        assert_raw_value_on_both_paths(Err::<Option<UnstructuredText>, _>("boom".to_string()));
    }

    #[test]
    fn raw_unstructured_model_decoding_matches_wire_restrictions() {
        use golem_rust::schema::wit::direct;

        let french = Some(UnstructuredText::from_inline(
            "bonjour",
            golem_rust::agentic::AnyLanguage::new("fr"),
        ))
        .to_value();
        let err = Option::<UnstructuredText<MyLang>>::from_value(&french).unwrap_err();
        assert!(
            err.to_string()
                .contains("Language code 'fr' is not allowed")
        );
        assert!(
            direct::decode::<Option<UnstructuredText<MyLang>>>(
                golem_rust::encode_schema_value(&french).unwrap()
            )
            .is_err()
        );

        let json = Ok::<_, String>(UnstructuredBinary::from_inline(
            vec![5],
            "application/json".to_string(),
        ))
        .to_value();
        let err = Result::<UnstructuredBinary<MyMimeType>, String>::from_value(&json).unwrap_err();
        assert!(
            err.to_string()
                .contains("'application/json' is not allowed")
        );
        assert!(
            direct::decode::<Result<UnstructuredBinary<MyMimeType>, String>>(
                golem_rust::encode_schema_value(&json).unwrap()
            )
            .is_err()
        );

        let without_mime = SchemaValue::Variant(VariantValuePayload {
            case: 0,
            payload: Some(Box::new(SchemaValue::Binary(
                golem_rust::schema::BinaryValuePayload {
                    bytes: vec![41],
                    mime_type: None,
                },
            ))),
        });
        assert!(matches!(
            UnstructuredBinary::<MyMimeType>::from_value(&without_mime).unwrap(),
            UnstructuredBinary::Inline { data, mime_type: MyMimeType::PlainText } if data == [41]
        ));

        for case in [0, 2] {
            let value = SchemaValue::Variant(VariantValuePayload {
                case,
                payload: Some(Box::new(SchemaValue::Url {
                    url: "https://example.com".to_string(),
                })),
            });
            assert!(UnstructuredText::<MyLang>::from_value(&value).is_err());
            assert!(UnstructuredBinary::<MyMimeType>::from_value(&value).is_err());
        }
        assert!(UnstructuredBinary::<MyMimeType>::from_value(&SchemaValue::Bool(true)).is_err());
    }

    async fn invoke_raw_response_agent<T: IntoSchema + FromSchema>(method: &str, value: T) -> T {
        let agent = RawResponseAgentImpl;
        let input = golem_rust::encode_schema_value(&SchemaValue::Record {
            fields: vec![value.to_value()],
        })
        .unwrap();
        let output = agent
            .invoke(method.to_string(), input, InvocationContext::anonymous())
            .await
            .unwrap();
        let output = golem_rust::decode_schema_value(output.value.expect("raw output")).unwrap();
        T::from_value(&output).unwrap()
    }

    #[test]
    async fn raw_unstructured_agent_definition_dispatch_interoperates_with_model_encoding() {
        let png = || UnstructuredBinary::from_inline(vec![9, 8, 7], MyMimeType::PngImage);
        let cases: Vec<Result<Option<UnstructuredBinary<MyMimeType>>, String>> = vec![
            Ok(Some(png())),
            Ok(Some(UnstructuredBinary::from_url(
                "https://example.com/raw",
            ))),
            Ok(None),
            Err("missing".to_string()),
        ];
        for value in cases {
            let expected = value.to_value();
            let echoed = invoke_raw_response_agent("fallible_optional_binary", value).await;
            assert_eq!(echoed.to_value(), expected);
        }

        let echoed = invoke_raw_response_agent("binary", png()).await;
        assert_eq!(echoed.to_value(), png().to_value());
        let echoed = invoke_raw_response_agent("optional_binary", Some(png())).await;
        assert_eq!(echoed.to_value(), Some(png()).to_value());
        let echoed = invoke_raw_response_agent(
            "fallible_binary",
            Err::<UnstructuredBinary<MyMimeType>, _>("nope".to_string()),
        )
        .await;
        assert_eq!(echoed.unwrap_err(), "nope");

        let german = || UnstructuredText::from_inline("hallo", MyLang::German);
        let echoed = invoke_raw_response_agent("text", german()).await;
        assert_eq!(echoed.to_value(), german().to_value());
        let echoed = invoke_raw_response_agent("fallible_text", Ok::<_, String>(german())).await;
        assert_eq!(echoed.to_value(), Ok::<_, String>(german()).to_value());
        let echoed = invoke_raw_response_agent("optional_text", None::<UnstructuredText>).await;
        assert!(echoed.is_none());
        let value = Ok::<_, String>(Some(UnstructuredText::from_inline_any("plain")));
        let expected = value.to_value();
        let echoed = invoke_raw_response_agent("fallible_optional_text", value).await;
        assert_eq!(echoed.to_value(), expected);
    }

    #[derive(IntoSchema, FromSchema, PartialEq, Debug, Clone)]
    enum EnumCasePayloadNames {
        Unit,
        NamedRecord { name: String, value: bool },
        MultiTuple(u32, u64),
    }

    #[test]
    fn enum_case_payload_type_name_uses_case_name() {
        let graph = golem_rust::schema::try_into_schema_graph::<EnumCasePayloadNames>()
            .expect("failed to build schema graph");
        let SchemaType::Ref { id, .. } = &graph.root else {
            panic!("expected named enum root");
        };
        let def = graph.lookup(id).expect("missing enum definition");
        let SchemaType::Variant { cases, .. } = &def.body else {
            panic!("expected variant root node");
        };

        let named_record = cases
            .iter()
            .find(|case| case.name == "NamedRecord")
            .and_then(|case| case.payload.as_ref())
            .expect("missing NamedRecord case payload type");
        let SchemaType::Record { fields, .. } = named_record else {
            panic!("expected NamedRecord payload to be a record");
        };
        assert_eq!(fields[0].name, "name");
        assert_eq!(fields[1].name, "value");

        let multi_tuple = cases
            .iter()
            .find(|case| case.name == "MultiTuple")
            .and_then(|case| case.payload.as_ref())
            .expect("missing MultiTuple case payload type");
        assert!(matches!(multi_tuple, SchemaType::Tuple { .. }));
    }

    #[agent_definition(mount = "/test")]
    trait AllHttpMethodsAgent {
        fn new() -> Self;

        #[endpoint(get = "/get")]
        fn get_method(&self) -> String;

        #[endpoint(post = "/post")]
        fn post_method(&self) -> String;

        #[endpoint(put = "/put")]
        fn put_method(&self) -> String;

        #[endpoint(delete = "/delete")]
        fn delete_method(&self) -> String;

        #[endpoint(patch = "/patch")]
        fn patch_method(&self) -> String;
    }

    struct AllHttpMethodsAgentImpl;

    #[agent_implementation]
    impl AllHttpMethodsAgent for AllHttpMethodsAgentImpl {
        fn new() -> Self {
            AllHttpMethodsAgentImpl
        }

        fn get_method(&self) -> String {
            "GET".to_string()
        }

        fn post_method(&self) -> String {
            "POST".to_string()
        }

        fn put_method(&self) -> String {
            "PUT".to_string()
        }

        fn delete_method(&self) -> String {
            "DELETE".to_string()
        }

        fn patch_method(&self) -> String {
            "PATCH".to_string()
        }
    }

    struct HttpRouterAgent;

    #[http_router(
        name = "HttpRouterAgent",
        mount = "/raw",
        auth = false,
        cors = ["https://allowed.test"],
    )]
    impl HttpRouter for HttpRouterAgent {
        type Config = ();

        fn new(_: golem_rust::agentic::Config<Self::Config>) -> Self {
            Self
        }

        async fn handle(&self, request: HttpRequest) -> HttpResponse {
            HttpResponse {
                status: 200,
                headers: request.headers,
                body: request.body,
            }
        }
    }

    #[test]
    fn test_all_http_methods_supported() {
        use golem_rust::agentic::get_all_agent_types;
        use golem_rust::golem_agentic::golem::agent::common::HttpMethod;
        use golem_rust::golem_schema::http::wit::wire as http;

        let agent_types = get_all_agent_types();

        let agent = agent_types
            .iter()
            .find(|a| a.type_name == "AllHttpMethodsAgent")
            .expect("AllHttpMethodsAgent not found");

        assert!(matches!(agent.kind, AgentTypeKind::Regular));

        let expected_methods = vec![
            ("get_method", http::HttpMethod::Get),
            ("post_method", http::HttpMethod::Post),
            ("put_method", http::HttpMethod::Put),
            ("delete_method", http::HttpMethod::Delete),
            ("patch_method", http::HttpMethod::Patch),
        ];

        for (method_name, expected_http_method) in expected_methods {
            let method = agent
                .methods
                .iter()
                .find(|m| m.name == method_name)
                .unwrap_or_else(|| panic!("Method {} not found", method_name));

            assert_eq!(
                method.http_endpoint.len(),
                1,
                "Method {} should have exactly one HTTP endpoint",
                method_name
            );

            let endpoint = &method.http_endpoint[0];
            let HttpMethod::Method(actual) = &endpoint.http_method else {
                panic!("Expected a concrete HTTP method for {}", method_name);
            };
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(&expected_http_method),
                "HTTP method mismatch for {}",
                method_name
            );
        }

        let router = agent_types
            .iter()
            .find(|agent| agent.type_name == "HttpRouterAgent")
            .expect("HttpRouterAgent not found");
        assert!(matches!(router.kind, AgentTypeKind::HttpRouter));
        assert!(matches!(router.mode, AgentMode::Ephemeral));
        assert!(matches!(router.snapshotting, Snapshotting::Disabled));

        let mount = router.http_mount.as_ref().expect("HTTP mount not found");
        assert_eq!(
            mount.auth_details.as_ref().map(|auth| auth.required),
            Some(false)
        );
        assert_eq!(
            mount.cors_options.allowed_patterns,
            vec!["https://allowed.test"]
        );

        let route = router
            .methods
            .iter()
            .find(|method| method.name == "handle")
            .expect("handle method not found");
        assert_eq!(route.http_endpoint.len(), 1);
        assert!(matches!(
            route.http_endpoint[0].http_method,
            golem_rust::golem_agentic::golem::agent::common::HttpMethod::Any
        ));
        assert!(route.http_endpoint[0].path_suffix.is_empty());
    }

    static PARTS_CONSTRUCTIONS: AtomicUsize = AtomicUsize::new(0);
    static PARTS_RESTORATIONS: AtomicUsize = AtomicUsize::new(0);

    #[derive(golem_rust::serde::Serialize, golem_rust::serde::Deserialize)]
    struct PartsSavedState {
        revision: u32,
    }

    #[agent_definition(snapshotting = "enabled")]
    trait MultipartIndexAgent {
        fn new(revision: u32) -> Self;
        fn revision(&self) -> u32;
    }

    struct MultipartIndexAgentImpl {
        revision: u32,
        index: Vec<u8>,
    }

    #[agent_implementation]
    impl MultipartIndexAgent for MultipartIndexAgentImpl {
        fn new(revision: u32) -> Self {
            PARTS_CONSTRUCTIONS.fetch_add(1, Ordering::SeqCst);
            Self {
                revision,
                index: vec![],
            }
        }

        fn revision(&self) -> u32 {
            self.revision
        }

        async fn save_snapshot_parts(
            &self,
        ) -> Result<golem_rust::agentic::MultipartSnapshot, String> {
            golem_rust::agentic::MultipartSnapshot::from_state(
                &PartsSavedState {
                    revision: self.revision,
                },
                std::collections::BTreeMap::from([(
                    "index".to_string(),
                    golem_rust::agentic::SnapshotPart {
                        bytes: self.index.clone(),
                        content_type: "application/octet-stream".to_string(),
                    },
                )]),
            )
        }

        async fn load_snapshot_parts(
            snapshot: golem_rust::agentic::MultipartSnapshot,
            _context: golem_rust::agentic::SnapshotRestoreContext,
        ) -> Result<Self, String> {
            PARTS_RESTORATIONS.fetch_add(1, Ordering::SeqCst);
            let saved: PartsSavedState = snapshot.decode_state()?;
            let index = snapshot
                .require_part("index", "application/octet-stream")?
                .to_vec();
            Ok(Self {
                revision: saved.revision,
                index,
            })
        }
    }

    #[test]
    async fn multipart_hooks_restore_fresh_nonserde_live_state_and_reject_wrong_modes() {
        use golem_rust::agentic::{SnapshotRestoreContext, with_agent_initiator};
        MultipartIndexAgentImpl::__register_agent_type();
        PARTS_CONSTRUCTIONS.store(0, Ordering::SeqCst);
        PARTS_RESTORATIONS.store(0, Ordering::SeqCst);
        let bytes: Vec<u8> = (0..=255).chain([13, 10]).collect();
        let instance = MultipartIndexAgentImpl {
            revision: 17,
            index: bytes.clone(),
        };
        let saved = instance.save_snapshot_base().await.unwrap();
        assert!(matches!(&saved, SnapshotData::Multipart { .. }));
        let agent_type = AgentTypeName("MultipartIndexAgent".to_string());
        let context = || SnapshotRestoreContext {
            agent_type: agent_type.0.clone(),
            parameters: wire_input(vec![SchemaValue::U32(0)]),
            agent_id: golem_rust::AgentId::new(golem_rust::Uuid::nil()),
        };
        for wrong in [
            SnapshotData::Json(b"null".to_vec()),
            SnapshotData::Bytes(vec![]),
            SnapshotData::Multipart {
                state: b"1e400".to_vec(),
                parts: Default::default(),
            },
            SnapshotData::Multipart {
                state: br#""\uD800""#.to_vec(),
                parts: Default::default(),
            },
            SnapshotData::Multipart {
                state: b"{".to_vec(),
                parts: Default::default(),
            },
        ] {
            let context = context();
            let result = with_agent_initiator(
                |initiator| async move { initiator.restore(wrong, context).await },
                &agent_type,
            )
            .await;
            assert!(result.is_err());
        }
        assert_eq!(PARTS_RESTORATIONS.load(Ordering::SeqCst), 0);
        let context = context();
        let restored = with_agent_initiator(
            |initiator| async move { initiator.restore(saved, context).await },
            &agent_type,
        )
        .await
        .unwrap();
        assert_eq!(PARTS_CONSTRUCTIONS.load(Ordering::SeqCst), 0);
        assert_eq!(PARTS_RESTORATIONS.load(Ordering::SeqCst), 1);
        let saved: golem_rust::agentic::MultipartSnapshot = restored
            .agent
            .save_snapshot_base()
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(saved.state, serde_json::json!({ "revision": 17 }));
        assert_eq!(
            saved
                .require_part("index", "application/octet-stream")
                .unwrap(),
            bytes
        );
        assert_eq!(restored.agent.get_definition().methods.len(), 1);
    }

    #[agent_definition]
    trait SharedCounter {
        fn new(name: String) -> Self;
        async fn wait_for_release(&self) -> u32;
        fn release(&self) -> u32;
    }

    struct SharedCounterImpl {
        release: std::cell::RefCell<Option<futures::channel::oneshot::Sender<()>>>,
        calls: std::cell::Cell<u32>,
    }

    #[agent_implementation]
    impl SharedCounter for SharedCounterImpl {
        fn new(_name: String) -> Self {
            SharedCounterImpl {
                release: std::cell::RefCell::new(None),
                calls: std::cell::Cell::new(0),
            }
        }

        async fn wait_for_release(&self) -> u32 {
            let (release, released) = futures::channel::oneshot::channel();
            *self.release.borrow_mut() = Some(release);
            released.await.unwrap();
            self.calls.set(self.calls.get() + 1);
            self.calls.get()
        }

        fn release(&self) -> u32 {
            self.release.borrow_mut().take().unwrap().send(()).unwrap();
            self.calls.set(self.calls.get() + 1);
            self.calls.get()
        }
    }

    #[test]
    async fn non_serial_agent_runs_overlapping_invocations_on_the_shared_value() {
        use golem_rust::agentic::with_agent_initiator;
        use golem_rust::schema::wit::direct;

        SharedCounterImpl::__register_agent_type();
        let agent_type = AgentTypeName("SharedCounter".to_string());
        assert!(
            !golem_rust::agentic::get_agent_type_by_name(&agent_type)
                .unwrap()
                .serial
        );
        let resolved = with_agent_initiator(
            |initiator| async move {
                initiator
                    .initiate(
                        wire_input(vec![SchemaValue::String("shared".to_string())]),
                        InvocationContext::anonymous(),
                    )
                    .await
            },
            &agent_type,
        )
        .await
        .unwrap();

        #[derive(IntoWire)]
        struct NoArguments {}
        let call = |method: &str| {
            resolved.agent.invoke(
                method.to_string(),
                direct::encode(&NoArguments {}).unwrap(),
                InvocationContext::anonymous(),
            )
        };
        // The first call waits inside the agent until the second one releases it, so the two
        // invocations hold the agent value at the same time.
        let (waited, released) = futures::join!(call("wait_for_release"), call("release"));
        assert_eq!(
            direct::decode::<u32>(released.unwrap().value.unwrap()).unwrap(),
            1
        );
        assert_eq!(
            direct::decode::<u32>(waited.unwrap().value.unwrap()).unwrap(),
            2
        );
    }
}

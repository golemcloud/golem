use effect_fixture_guest_client::{
    EffectFixture, Header, Items, TransformInRequest, TransformStreamInRequest,
    TransformStreamInRequestItems, new_transform_stream_in_request_items_stream,
};
use golem_rust::agentic::{DynamicToolClient, PrincipalRef, get_tool_type, spawn_local};
use golem_rust::permissions;
use golem_rust::schema::wit::GuestPermissionCardHandle;
use golem_rust::{
    DynamicAgentClient, FromSchema, GolemReflectError, IntoSchema, MethodOnlyAgentClientDefinition,
    SchemaValue, TypedSchemaValue, agent_definition, agent_implementation, get_agent_type,
    get_agent_type_for,
};
use std::cell::Cell;
use std::rc::Rc;

#[derive(IntoSchema)]
struct PrincipalPeerId {
    tenant: String,
    owner: PrincipalRef,
}

#[derive(IntoSchema)]
struct EmptyAgentInput {}

#[agent_definition(serial = true)]
pub trait RustPeer {
    fn new(name: String) -> Self;
    async fn echo(&self, value: String) -> String;
    async fn call_effect(&self, tenant: String, request_id: String) -> String;
    async fn call_effect_failure(&self, tenant: String, request_id: String) -> String;
    async fn call_effect_stream(&self, tenant: String) -> String;
    async fn nonfinite(&self, kind: String) -> f64;
    async fn permission_card_through_effect(&self, tenant: String) -> String;
    async fn reflected_ts_tool(&self, label: String) -> String;
    async fn reflected_optional_tool(&self) -> String;
    async fn reflected_ts_agent(&self) -> String;
    async fn principal_identity_round_trip(&self) -> String;
}

struct RustPeerImpl {
    name: String,
}

#[agent_implementation]
impl RustPeer for RustPeerImpl {
    fn new(name: String) -> Self {
        Self { name }
    }
    async fn echo(&self, value: String) -> String {
        format!("rust:{}:{value}", self.name)
    }
    async fn reflected_ts_agent(&self) -> String {
        let result = async {
            let agent_type = get_agent_type("TsPeer").await?;
            let client = agent_type
                .client()
                .upsert_json(
                    &serde_json::json!({ "name": format!("rust-reflected-{}", self.name) }),
                )
                .await?;
            let count = client.method("scheduledCount")?;
            let mark = client.method("markScheduled")?;
            let empty = SchemaValue::Record { fields: vec![] };
            let before_json = count.invoke_json(&serde_json::json!({})).await?;
            let before_native = count.invoke_value(empty.clone()).await?;
            mark.invoke_value(empty.clone()).await?;
            let after_json = count.invoke_json(&serde_json::json!({})).await?;
            let discovered = get_agent_type_for(&before_json.metadata.agent_id).await?;
            let rebound = discovered
                .client()
                .get_by_id(&before_json.metadata.agent_id)
                .await?;
            let rebound_count = rebound
                .method("scheduledCount")?
                .invoke_value(empty.clone())
                .await?;
            let dynamic = DynamicAgentClient::from_agent_id(&before_json.metadata.agent_id).await?;
            let dynamic_count = dynamic.method("scheduledCount").invoke_value(empty).await?;
            Ok::<_, GolemReflectError>(format!(
                "{}|{}|{}|{:?}|{}|{:?}|{:?}",
                rebound.agent_id().await? == before_json.metadata.agent_id,
                discovered.name(),
                before_json
                    .value
                    .map_or("unit".to_string(), |value| value.to_string()),
                before_native.value,
                after_json
                    .value
                    .map_or("unit".to_string(), |value| value.to_string()),
                rebound_count.value,
                dynamic_count.value,
            ))
        }
        .await;
        result.unwrap_or_else(|error| format!("error:{error}"))
    }
    async fn principal_identity_round_trip(&self) -> String {
        let result: Result<String, GolemReflectError> = async {
            let tenant = format!("principal-rust-{}", self.name);
            let owner = PrincipalRef::new("https://cross-sdk.example", "rust");
            let agent_type = get_agent_type("TsPrincipalPeer").await?;
            let reflected = agent_type
                .client()
                .upsert_json(&serde_json::json!({
                    "tenant": tenant,
                    "owner": { "issuer": owner.issuer(), "subject": owner.subject() },
                }))
                .await?;
            let first = reflected
                .method("value")?
                .invoke_json(&serde_json::json!({}))
                .await?;
            let host_id = first.metadata.agent_id;
            let full = MethodOnlyAgentClientDefinition::builder()
                .durable::<PrincipalPeerId>("TsPrincipalPeer")
                .method::<EmptyAgentInput, String>("value")?
                .build();
            let method_only = MethodOnlyAgentClientDefinition::builder()
                .method_only()
                .method::<EmptyAgentInput, String>("value")?
                .build();
            let local_id = full
                .upsert(&PrincipalPeerId {
                    tenant: tenant.clone(),
                    owner,
                })
                .await?
                .agent_id()
                .await?;
            if local_id != host_id {
                return Ok("identity-mismatch".to_string());
            }
            let full_call = full
                .get_by_id(&host_id)
                .await?
                .method::<EmptyAgentInput, String>("value")?
                .invoke(&EmptyAgentInput {})
                .await?;
            let method_call = method_only
                .get_by_id(&host_id)
                .await?
                .method::<EmptyAgentInput, String>("value")?
                .invoke(&EmptyAgentInput {})
                .await?;
            Ok(format!(
                "{}|{}|{}",
                first
                    .value
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                full_call.value.unwrap_or_default(),
                method_call.value.unwrap_or_default(),
            ))
        }
        .await;
        result.unwrap_or_else(|error| format!("error:{error}"))
    }
    async fn reflected_ts_tool(&self, label: String) -> String {
        let result = async {
            let tool = get_tool_type("ts-cross-plain").await?;
            let command = tool.command(&[])?;
            let value = SchemaValue::Record {
                fields: vec![SchemaValue::String(label.clone())],
            };
            let native = command.invoke_value(value).await?;
            let json = command
                .invoke_json(&serde_json::json!({ "label": label }))
                .await?;
            let invalid = command
                .invoke_json(&serde_json::json!({ "label": 42 }))
                .await;
            let mut input_schema = command.input_schema().graph().clone();
            input_schema.root = command.input_schema().root().clone();
            let input = TypedSchemaValue::new(
                input_schema,
                SchemaValue::Record {
                    fields: vec![SchemaValue::String(label)],
                },
            );
            let dynamic = DynamicToolClient::new("ts-cross-plain")
                .invoke(&[], &input)
                .await
                .map_err(golem_rust::agentic::ToolReflectionError::Tool)?;
            Ok::<_, golem_rust::agentic::ToolReflectionError>((
                native,
                json,
                invalid.is_err(),
                dynamic,
            ))
        }
        .await;
        match result {
            Ok((Some(SchemaValue::String(native)), Some(json), invalid, dynamic)) => {
                format!(
                    "{native}|{json}|{invalid}|{:?}",
                    dynamic.result.map(|value| value.into_parts().1)
                )
            }
            Ok(_) => "unexpected tool output".to_string(),
            Err(error) => format!("error:{error}"),
        }
    }
    async fn reflected_optional_tool(&self) -> String {
        let result = async {
            let tool = get_tool_type("ts-optional-reflection").await?;
            let command = tool.command(&[])?;
            let omitted_json = command
                .invoke_json(&serde_json::json!({ "maybe": null }))
                .await?;
            let supplied_json = command
                .invoke_json(&serde_json::json!({ "maybe": "supplied" }))
                .await?;
            let omitted_native = command
                .invoke_value(SchemaValue::Record {
                    fields: vec![SchemaValue::Option { inner: None }],
                })
                .await?;
            let supplied_native = command
                .invoke_value(SchemaValue::Record {
                    fields: vec![SchemaValue::Option {
                        inner: Some(Box::new(SchemaValue::String("supplied".to_string()))),
                    }],
                })
                .await?;
            Ok::<_, golem_rust::agentic::ToolReflectionError>(format!(
                "{}|{}|{}|{}",
                omitted_json
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unexpected".to_string()),
                supplied_json
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unexpected".to_string()),
                match omitted_native {
                    Some(SchemaValue::String(value)) => value,
                    _ => "unexpected".to_string(),
                },
                match supplied_native {
                    Some(SchemaValue::String(value)) => value,
                    _ => "unexpected".to_string(),
                },
            ))
        }
        .await;
        result.unwrap_or_else(|error| format!("error:{error}"))
    }
    async fn call_effect(&self, tenant: String, request_id: String) -> String {
        let client = EffectFixture::create(
            tenant,
            golem_rust::CreateOptions {
                config: Some("rust-override".into()),
                ..Default::default()
            },
        )
        .await
        .expect("generated Effect client");
        let request = TransformInRequest {
            header: Header {
                request_id,
                flags: vec![true, false, true],
            },
            items: vec![Items {
                sku: "RUST".into(),
                quantities: vec![4.0, 5.0],
            }],
        };
        match client.transform(request).await {
            Ok(Ok(result)) => format!("{}:{}", result.summary, result.accepted[0].total),
            Ok(Err(error)) => format!("error:{}", error.code),
            Err(error) => format!("error:{error:?}"),
        }
    }
    async fn nonfinite(&self, kind: String) -> f64 {
        match kind.as_str() {
            "nan" => f64::NAN,
            "positive" => f64::INFINITY,
            _ => f64::NEG_INFINITY,
        }
    }
    async fn call_effect_failure(&self, tenant: String, request_id: String) -> String {
        let client = EffectFixture::create(
            tenant,
            golem_rust::CreateOptions {
                config: Some("rust-failure".into()),
                ..Default::default()
            },
        )
        .await
        .expect("generated Effect client");
        let request = TransformInRequest {
            header: Header {
                request_id,
                flags: vec![false],
            },
            items: vec![],
        };
        match client.transform(request).await {
            Ok(Err(error)) => format!("{}:{}", error.code, error.request_id),
            Ok(Ok(result)) => format!("unexpected:{}", result.summary),
            Err(error) => format!("transport:{error:?}"),
        }
    }
    async fn call_effect_stream(&self, tenant: String) -> String {
        let (mut writer, input) = new_transform_stream_in_request_items_stream();
        let pulled = Rc::new(Cell::new(0_u32));
        let producer_pulled = pulled.clone();
        spawn_local(async move {
            for id in 1..=2050 {
                producer_pulled.set(id);
                let values = match id {
                    1 => vec![-3.5, 8.25],
                    2 => vec![101.0],
                    _ => vec![999.0],
                };
                if writer
                    .write_one(TransformStreamInRequestItems {
                        id: id as f64,
                        values,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let client = EffectFixture::upsert(tenant)
            .await
            .expect("generated Effect client");
        let mut output = client
            .transform_stream(TransformStreamInRequest {
                prefix: "rusty".into(),
                items: input,
            })
            .await
            .expect("Effect stream invocation")
            .items;
        let first = output
            .next()
            .await
            .expect("first output item")
            .expect("first item");
        let second = output
            .next()
            .await
            .expect("second output item")
            .expect("second item");
        drop(output);
        format!(
            "first:{}:{:?}|second:{}:{:?}|stopped-early:{}|output-closed:true",
            first.id,
            first.values,
            second.id,
            second.values,
            pulled.get() < 2050
        )
    }
    async fn permission_card_through_effect(&self, tenant: String) -> String {
        let permissions::PersistentCard::Concrete(card) =
            permissions::derive_from_wallet(&Default::default(), None)
                .await
                .expect("derive permission card")
        else {
            panic!("expected a concrete card");
        };
        let expected = card.id().await;
        let alias = GuestPermissionCardHandle::from_value(&card.to_value())
            .expect("permission card lowers to a card handle");
        let client = EffectFixture::upsert(tenant)
            .await
            .expect("generated Effect client");
        let returned = client
            .echo_permission_card(card)
            .await
            .expect("Effect permission card echo");
        let returned_id = returned.id().await;
        let old_consumed = !alias.is_present();
        format!(
            "same:{}:old-consumed:{}",
            expected == returned_id,
            old_consumed
        )
    }
}

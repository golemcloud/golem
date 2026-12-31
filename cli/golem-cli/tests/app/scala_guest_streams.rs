// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.

use super::{TestContext, cmd, flag};
use golem_cli::{fs, versions};
use indoc::{formatdoc, indoc};
use test_r::{test, timeout};

async fn deployed_scala_streams_context() -> TestContext {
    let mut ctx = TestContext::new();
    ctx.start_server().await;
    fs::create_dir_all(ctx.cwd_path_join("scala-guest-streams")).unwrap();
    ctx.cd("scala-guest-streams");
    for (template, component) in [("rust", "provider"), ("scala", "consumer")] {
        let output = ctx
            .cli([
                flag::YES,
                cmd::NEW,
                ".",
                flag::TEMPLATE,
                template,
                flag::COMPONENT_NAME,
                &format!("scala-guest-streams:{component}"),
            ])
            .await;
        assert!(output.success_or_dump());
    }
    fs::write_str(
        ctx.cwd_path_join("golem.yaml"),
        formatdoc! {r#"
        manifestVersion: {version}
        app: scala-guest-streams
        tools:
          bash:
            release: {{ account: builtin-tool-owner@golem.cloud, name: bash, version: "{bash_version}" }}
            filesystemAccess: allowed
        environments:
          local:
            server: local
        components:
          scala-guest-streams:provider:
            dir: provider
            templates: rust
          scala-guest-streams:consumer:
            dir: consumer
            templates: scala
            dependencies:
              agents:
                - scala-guest-streams:provider/StreamProvider
    "#, version = versions::sdk::MANIFEST, bash_version = golem_common::model::tool::BUILTIN_BASH_TOOL_VERSION},
    )
    .unwrap();
    fs::write_str(ctx.cwd_path_join("provider/src/lib.rs"), indoc! {r#"
        use golem_rust::{agent_definition, agent_implementation, IntoSchema, FromSchema, IntoWire, FromWire, WireSchema};
        use golem_rust::agentic::{AgentStream, Cancelled, InvocationContext, spawn_local};

        #[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
        pub struct Item { pub label: String, pub children: Vec<Item> }
        #[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
        pub struct Bundle { pub optional: Option<AgentStream<Item>>, pub siblings: Vec<AgentStream<Item>> }

        #[agent_definition(serial = true)]
        pub trait StreamProvider {
            fn new(name: String) -> Self;
            fn exchange(&self, input: AgentStream<Item>) -> AgentStream<Item>;
            fn forward(&self, input: Bundle) -> Bundle;
            fn nested(&self, input: AgentStream<AgentStream<Item>>) -> AgentStream<AgentStream<Item>>;
            fn produce(&self) -> AgentStream<Item>;
            fn application_error(&self) -> AgentStream<Result<String, String>>;
            fn declared_failure(&self) -> AgentStream<u32>;
            fn malformed(&self) -> AgentStream<u32>;
            async fn consume(&self, input: AgentStream<Item>) -> String;
            async fn hold(&self, input: AgentStream<Item>) -> String;
            async fn cooperative_hold(&self, input: AgentStream<Item>, context: InvocationContext) -> Result<String, Cancelled>;
            fn drop_input(&self, input: AgentStream<Item>) -> String;
            fn status(&self) -> String;
        }
        struct StreamProviderImpl;
        #[agent_implementation]
        impl StreamProvider for StreamProviderImpl {
            fn new(_name: String) -> Self { Self }
            fn exchange(&self, input: AgentStream<Item>) -> AgentStream<Item> { input }
            fn forward(&self, input: Bundle) -> Bundle { input }
            fn nested(&self, input: AgentStream<AgentStream<Item>>) -> AgentStream<AgentStream<Item>> { input }
            fn produce(&self) -> AgentStream<Item> {
                let (mut writer, stream) = AgentStream::new();
                spawn_local(async move {
                    let _ = writer.write_all(vec![Item { label: "remote".into(), children: vec![] }]).await;
                    let _ = writer.close().await;
                });
                stream
            }
            fn application_error(&self) -> AgentStream<Result<String, String>> {
                let (mut writer, stream) = AgentStream::new();
                spawn_local(async move {
                    writer.write_all([Ok("before".into()), Err("recoverable".into()), Ok("after".into())]).await.unwrap();
                    writer.close().await.unwrap();
                });
                stream
            }
            fn declared_failure(&self) -> AgentStream<u32> {
                let (mut writer, stream) = AgentStream::new();
                spawn_local(async move {
                    writer.write_all([17, 29]).await.unwrap();
                    let value = golem_rust::schema::try_into_typed_schema_value(&73u32).unwrap();
                    writer.finish(Err(golem_rust::agentic::StreamError::Failed(Box::new(value)))).await.unwrap();
                });
                stream
            }
            fn malformed(&self) -> AgentStream<u32> {
                let (mut writer, stream) = golem_rust::schema::wit::new_schema_value_stream();
                let (completion, outcome) = golem_rust::schema::wit::new_schema_stream_outcome();
                spawn_local(async move {
                    let _ = writer.write_one(golem_rust::schema::wit::wire::SchemaValueTree {
                        value_nodes: vec![], root: 0,
                    }).await;
                    drop(writer);
                    let _ = completion.write(Some(Ok(()))).await;
                });
                AgentStream::from_schema_stream_with_wire_decoder(
                    golem_rust::schema::SchemaValueStream::from_native(stream, outcome),
                    |tree| golem_rust::schema::wit::direct::decode(tree).map_err(|e| e.to_string()),
                )
            }
            async fn consume(&self, input: AgentStream<Item>) -> String {
                input.collect().await.unwrap().into_iter().map(|item| item.label).collect::<Vec<_>>().join(",")
            }
            async fn hold(&self, input: AgentStream<Item>) -> String {
                let _input = input;
                std::future::pending().await
            }
            async fn cooperative_hold(&self, mut input: AgentStream<Item>, context: InvocationContext) -> Result<String, Cancelled> {
                assert!(input.next().await.unwrap().is_ok());
                let cancelled = context.signal().cancelled().await;
                drop(input);
                Err(cancelled)
            }
            fn drop_input(&self, input: AgentStream<Item>) -> String { drop(input); "dropped".into() }
            fn status(&self) -> String { "ready".into() }
        }
    "#}).unwrap();
    let scala_dir = ctx.cwd_path_join("consumer/src/main/scala");
    // Replace the scaffold's counter with the consumer under test.
    std::fs::remove_dir_all(&scala_dir).unwrap();
    fs::create_dir_all(scala_dir.join("consumer")).unwrap();
    fs::write_str(scala_dir.join("consumer/StreamConsumer.scala"), indoc! {r#"
        package consumer
        import golem.BaseAgent
        import golem.reflection.{GolemReflectError, ToolClientDefinition}
        import golem.runtime.annotations.{agentDefinition, agentImplementation, toolDefinition}
        import golem.schema.AgentStream
        import golem.tool.ToolRpcFailure
        import golem.bridge.client.stream_provider.{StreamProviderClient, Item, Bundle}
        import scala.concurrent.{Future, Promise}
        import golem.concurrent.Implicits.global
        import golem.concurrent.CancellationController
        import zio.blocks.streams.Stream

        @toolDefinition(name = "scala-construction-probe")
        trait ConstructionProbeTool {
          def ping(): String
        }

        @agentDefinition()
        trait StreamConsumer extends BaseAgent {
          class Id(val name: String)
          def run(): Future[String]
          def nested(): Future[String]
          def cancel(): Future[String]
          def recoverable(): Future[String]
          def fatal(): Future[String]
          def invalidToolTarget(): String
        }
        @agentImplementation()
        final class StreamConsumerImpl(private val name: String) extends StreamConsumer {
          private def stream[A](values: List[A]): AgentStream[A] =
            AgentStream.fromStream(Stream.fromIterable(values))
          private def collect[A](input: AgentStream[A]): Future[List[A]] =
            input.pull().flatMap {
              case None => input.close().map(_ => Nil)
              case Some(value) => collect(input).map(value :: _)
            }
          def run(): Future[String] = {
            val item = Item("root", List(Item("child", Nil)))
            for {
              first <- StreamProviderClient.upsert(name + "-first")
              second <- StreamProviderClient.upsert(name + "-second")
              echoed <- first.exchange(stream(List(item)))
              forwarded <- second.exchange(echoed)
              values <- collect(forwarded)
              produced <- first.produce()
              consumed <- second.consume(produced)
              bundle <- first.forward(Bundle(Some(stream(List(item))), List(stream(List(item)), stream(Nil))))
              optional <- collect(bundle.optional.get)
              siblings <- Future.sequence(bundle.siblings.map(collect))
              dropped <- first.dropInput(stream(List(item)))
              unread <- first.produce()
              _ <- unread.close()
              ready <- first.status()
            } yield {
              require(values == List(item) && consumed == "remote")
              require(optional == List(item) && siblings == List(List(item), Nil))
              require(dropped == "dropped" && ready == "ready")
              "scala-streams-ok"
            }
          }
          def nested(): Future[String] = {
            val item = Item("nested", List(Item("child", Nil)))
            for {
              provider <- StreamProviderClient.upsert(name + "-nested")
              outer <- provider.nested(stream(List(stream(List(item)))))
              inner <- outer.pull().map(_.get)
              values <- collect(inner)
              end <- outer.pull()
              _ <- outer.close()
              ready <- provider.status()
            } yield {
              require(values == List(item) && end.isEmpty && ready == "ready")
              "scala-nested-ok"
            }
          }
          def cancel(): Future[String] = {
            val provider = StreamProviderClient.upsert(name + "-cancel")
            val controller = new CancellationController
            val pulled = Promise[Unit]()
            var sent = false
            val input = AgentStream.fromPull[Item](() => {
              if (sent) Future.successful(None)
              else {
                sent = true
                pulled.trySuccess(())
                Future.successful(Some(Item("cancel", Nil)))
              }
            })
            val result = provider.flatMap(_.cooperativeHold(input, signal = controller.signal))
            for {
              _ <- pulled.future
              _ = controller.abort()
              cancelled <- result.map(_ => false).recover {
                case error if error eq controller.signal.reason => true
              }
              ready <- provider.flatMap(_.status())
            } yield {
              require(cancelled && ready == "ready")
              "scala-cancel-ok"
            }
          }
          def recoverable(): Future[String] = {
            for {
              provider <- StreamProviderClient.upsert(name + "-recoverable")
              input <- provider.applicationError()
              values <- collect(input)
              ready <- provider.status()
            } yield {
              require(values == List(Right("before"), Left("recoverable"), Right("after")))
              require(ready == "ready")
              "scala-recoverable-ok"
            }
          }
          def fatal(): Future[String] = {
            for {
              provider <- StreamProviderClient.upsert(name + "-fatal")
              sibling <- provider.produce()
              input <- provider.declaredFailure()
              first <- input.pull()
              second <- input.pull()
              failed <- input.pull().map(_ => false).recover {
                case golem.schema.StreamError.Failed(value) =>
                  require(value.value == golem.schema.SchemaValue.U32Value(73))
                  true
              }
              end <- input.pull()
              siblingItems <- collect(sibling)
              ready <- provider.status()
            } yield {
              require(first.contains(golem.UInt(17)) && second.contains(golem.UInt(29)) && failed && end.isEmpty)
              require(siblingItems.map(_.label) == List("remote") && ready == "ready")
              "scala-failure-caught"
            }
          }
          def invalidToolTarget(): String = {
            val definition = ToolClientDefinition.named("NOT-valid")(
              (target: String) => ConstructionProbeToolClient(target)
            )
            definition.client match {
              case Left(GolemReflectError.ToolRpc(ToolRpcFailure.ProtocolError(message))) =>
                "scala-invalid-tool-recovered:" + message
              case Left(error) => "unexpected-error:" + error.toString
              case Right(_) => "unexpected-success"
            }
          }
        }
    "#}).unwrap();
    // Guest bridge sources belong to the consumer, not the provider's discovery input.
    let build_path = ctx.cwd_path_join("scala_guest_streams_consumer.sbt");
    let mut build = fs::read_to_string(&build_path).unwrap();
    build.push_str("\n  .settings(Compile / unmanagedSourceDirectories += (LocalRootProject / baseDirectory).value / \"golem-temp/bridge-sdk/scala/internal/stream-provider-guest-client/src/main/scala\")\n");
    fs::write_str(build_path, build).unwrap();
    let output = ctx.cli([flag::YES, cmd::BUILD]).await;
    assert!(output.success_or_dump());
    let output = ctx.cli([flag::YES, cmd::DEPLOY]).await;
    assert!(output.success_or_dump());
    ctx
}

#[test]
#[timeout("20 minutes")]
async fn test_scala_agent_guest_streams_e2e() {
    let ctx = deployed_scala_streams_context().await;
    let output = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "StreamConsumer(\"test\")",
            "run",
        ])
        .await;
    assert!(output.success_or_dump());
    assert!(output.stdout_contains("scala-streams-ok"));
    let invalid_target = ctx
        .cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "StreamConsumer(\"test\")",
            "invalidToolTarget",
        ])
        .await;
    assert!(invalid_target.success_or_dump());
    assert!(invalid_target.stdout_contains("scala-invalid-tool-recovered:"));
    for (method, expected) in [("cancel", "scala-cancel-ok"), ("nested", "scala-nested-ok")] {
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            ctx.cli([
                flag::YES,
                cmd::AGENT,
                cmd::INVOKE,
                "StreamConsumer(\"test\")",
                method,
            ]),
        )
        .await
        .expect("streaming invocation did not complete within two minutes");
        assert!(output.success_or_dump());
        assert!(output.stdout_contains(expected));
    }
}

#[test]
#[timeout("20 minutes")]
async fn test_scala_agent_guest_stream_producer_errors_e2e() {
    let ctx = deployed_scala_streams_context().await;
    let recoverable = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        ctx.cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "StreamConsumer(\"errors\")",
            "recoverable",
        ]),
    )
    .await
    .expect("recoverable result-item invocation timed out");
    assert!(recoverable.success_or_dump());
    assert!(recoverable.stdout_contains("scala-recoverable-ok"));

    let fatal = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        ctx.cli([
            flag::YES,
            cmd::AGENT,
            cmd::INVOKE,
            "StreamConsumer(\"fatal\")",
            "fatal",
        ]),
    )
    .await
    .expect("catchable producer failure invocation timed out");
    assert!(fatal.success_or_dump());
    assert!(fatal.stdout_contains("scala-failure-caught"));
}

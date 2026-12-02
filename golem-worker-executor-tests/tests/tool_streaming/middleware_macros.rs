// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE

macro_rules! setup_probe_chain {
    ($last:expr, $deps:expr, $provider:expr, $caller:expr, $names:expr,
     $context:ident, $environment:ident, $executor:ident, $provider_component:ident,
     $caller_component:ident, $middleware_metadata:ident, $agent_type:ident, $deployment:ident
     $(, configure = $configure:expr)?
     $(, agent_sockets = $agent_sockets:literal)?) => {
        let $context = TestContext::new($last);
        let $environment = Arc::new(TestEnvironmentStateService::default());
        let overrides = TestExecutorOverrides {
            environment_state_service: Some($environment.clone()),
            ..Default::default()
        };
        $(let overrides = TestExecutorOverrides {
            configure: Some($configure),
            ..overrides
        };)?
        $(let overrides = if $agent_sockets {
            overrides.with_agent_sockets()
        } else {
            overrides
        };)?
        let $executor = start_with_overrides(
            $deps,
            &$context,
            overrides,
        )
        .await?;
        let $provider_component = $executor
            .component_dep(&$context.default_environment_id, $provider)
            .store()
            .await?;
        let $caller_component = $executor
            .component_dep(&$context.default_environment_id, $caller)
            .store()
            .await?;
        let middleware_component = $executor
            .component(
                &$context.default_environment_id,
                "golem_it_tool_streaming_rust_middleware_release",
            )
            .name("golem-it:tool-streaming-middleware-step-acceptance")
            .store()
            .await?;
        let provider_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join(format!("{}.wasm", $provider.wasm_name)),
            false,
            true,
        )
        .await?;
        let $middleware_metadata = extract_component_metadata(
            &$deps
                .component_directory
                .join("golem_it_tool_streaming_rust_middleware_release.wasm"),
            false,
            true,
        )
        .await?;
        let $agent_type = AgentTypeName("ToolStreamingCaller".to_string());
        let tool_name = ToolName::try_from("middleware-probe").unwrap();
        let mut $deployment = rust_provider_deployment($context.account_id, &$provider_component, provider_metadata.tools).bound_to($agent_type.0.as_str()).build();
        let occurrences = $names
            .iter()
            .map(|name| {
                let definition = $middleware_metadata
                    .tool_middlewares
                    .iter()
                    .find(|definition| definition.name == *name)
                    .unwrap();
                (
                    definition.name.as_str(),
                    empty_middleware_parameters(definition),
                )
            })
            .collect();
        install_middleware_chain_from_source(
            &mut $deployment,
            &$agent_type,
            &tool_name,
            middleware_component.id,
            middleware_component.revision,
            "golem-it:tool-streaming-rust-middleware",
            &$middleware_metadata.tool_middlewares,
            occurrences,
        );
    };
}

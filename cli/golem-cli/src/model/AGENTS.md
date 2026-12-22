# Application model

- Keep the resolved application and its queries in `app.rs`. Put manifest assembly and validation in `app/app_builder.rs`. When a declaration affects environment selection, check both preload and full construction.
- Use `PartitionedPresets::for_tool` for tool presets so binding and provisioning apply the same rules. Keep HTTP and MCP domain resolution in `app/app_builder/deployment_domain.rs` so validation and deployment agree.
- Extend the matching tests under `app/test/` for bindings, presets or validation. Run `cargo test -p golem-cli --lib -- model::app::test --report-time`.

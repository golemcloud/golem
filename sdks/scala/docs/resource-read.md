# Resource read metadata

Use `@resource(payload = "stdout", notFound = "report-missing")` on a callable
method of a `@toolDefinition` trait to select an existing output stream and an
optional canonical error case. `payload = "result"` selects the existing structured
success result instead. `stdout` and `stderr` select declared output channels;
they do not create streams. The selected result or stream must exist.

`notFound` is optional. When present, it must name an existing error case using
its canonical kebab-case name, such as `report-missing` for `ReportMissing`.
Other declared errors remain ordinary errors. No new output or error type is
required. Grouping methods cannot carry `@resource`.

The descriptor and reflection expose `resourceRead: Option[ResourceReadSpec]`.
These declarations do not change invocation behavior, enable caching, imply
read-only behavior, or export the command. Resource serving is not available yet.
GOL-1660 will add MCP eligibility checks at deployment and explicit opt-in through
`mcp.resources`; the current manifest does not accept that option.

# A2A v1.0.1 examples

`spec-v1.0.1-examples.json` preserves the JSON, HTTP-with-JSON, and SSE examples
from [the v1.0.1 specification](https://github.com/a2aproject/A2A/blob/v1.0.1/docs/specification.md).
Each entry gives its section, source line, and verbatim fenced source. Values
come from that text, not from an upstream SDK. The source is Apache-2.0 licensed.

Complete conforming examples round-trip exactly through the typed wire codec.
The `Illustration` entries explain why an example cannot satisfy that assertion:
the specification also contains fragments, placeholders, invalid JSON, legacy
examples, and examples contradicting the normative schema. In particular §8.5
uses `security` instead of `securityRequirements`, and §6.4/§6.5 show problem
bodies instead of §11.6 errors.
These are not extra accepted wire formats.

The §6.2 stream omits REQUIRED identifiers in its updates. Some message examples
also omit `messageId`. Their decoded values re-encode with those fields restored
under §5.7; the fixture or test states those defaults explicitly.
REQUIRED-field tests follow `specification/a2a.proto` at the same tag.
Empty REQUIRED arrays are tested for encoding presence, not semantic validity
(§5.7 requires at least one element in a valid message).

# A2A v1.0.1 error mappings

`spec-v1.0.1-error-mappings.json` holds, for each A2A error, its JSON-RPC code,
gRPC status and HTTP status from the table of §5.4 of the specification, and
the `ErrorInfo` reason that §10.6 and §11.6 derive from the error type. The
values come from that text, not from an upstream SDK. The
codec tests of this crate and the A2A tests of `golem-worker-service` both read
it, so the two crates check one table.

# A2A v1.0.1 JSON Schema

`a2a-inspector-v1.0.1-schema.json` is `internal/validate/schemas/a2a-v1.0.json`
from [a2a-inspector](https://github.com/a2aproject/a2a-inspector) at commit
`275f52360168f49d359eaf390cc8ffe848cc291f`, unchanged. a2a-inspector generates
it from `specification/a2a.proto` of the A2A repository at `v1.0.1` with
bufbuild's `protoc-gen-jsonschema` (its `scripts/gen-schemas.sh`), and keeps each
message under `$defs`. It is Apache-2.0 licensed; see `LICENSE.a2a-inspector`.
The schema does not mark REQUIRED fields as required and allows empty REQUIRED
arrays, so tests that validate against it also check those rules themselves.

declare module 'golem:core/types@2.0.0' {
  /**
   * Parses a UUID from a string
   * @throws string
   */
  export function parseUuid(uuid: string): Uuid;
  /**
   * Converts a UUID to a string
   */
  export function uuidToString(uuid: Uuid): string;
  export class QuotaToken {
  }
  export class Secret {
  }
  export class SchemaValueStream {
    /**
     * Wraps items and their producer's explicit outcome for placement in a value tree.
     * Producers may supply only ok or failed. None means no explicit outcome:
     * body settlement supplies abandoned on normal return or trapped on a trap.
     */
    static wrap(reader: AsyncIterable<SchemaValueTree>, outcome: Promise<StreamOutcome | undefined>): Promise<SchemaValueStream>;
    /**
     * Consumes the wrapper. Completion resolves only after the reader consumes EOF.
     * Readers must await completion at EOF; a failed outcome is not a clean end.
     */
    static unwrap(value: SchemaValueStream): Promise<[AsyncIterable<SchemaValueTree>, Promise<StreamOutcome>]>;
  }
  export class PermissionCard {
  }
  /**
   * ============================================================
   * Carrier indices
   * ============================================================
   * Index into a `schema-graph`'s `type-nodes` list.
   */
  export type TypeNodeIndex = number;
  /**
   * Index into a `schema-value-tree`'s `value-nodes` list.
   */
  export type ValueNodeIndex = number;
  /**
   * Index into a `schema-graph`'s `defs` list.
   */
  export type DefIndex = number;
  /**
   * Stable, language-independent identifier for a named type definition.
   * Must be unique within the enclosing `schema-graph`. Conventional format
   * is a dot-separated namespace path (e.g., `"myapp.users.user"`). Each
   * SDK provides a default derivation rule (typically based on the local
   * language's type name); cross-language interop requires the same
   * `type-id` on every side, which users can pin via the SDK's `named`
   * attribute.
   */
  export type TypeId = string;
  /**
   * ============================================================
   * Common embedded value types
   * ============================================================
   */
  export type Uuid = {
    highBits: bigint;
    lowBits: bigint;
  };
  export type Datetime = {
    /** Seconds since the Unix epoch (UTC). */
    seconds: bigint;
    /** Nanoseconds since `seconds`, in `[0, 1_000_000_000)`. */
    nanoseconds: number;
  };
  export type EnvironmentId = {
    uuid: Uuid;
  };
  /**
   * ============================================================
   * Platform identifiers
   * ============================================================
   * Platform identifiers used by the schema-native surfaces. Keeping them
   * here lets migrated interfaces depend on a single core version.
   * Represents a Golem component
   */
  export type ComponentId = {
    uuid: Uuid;
  };
  /**
   * Represents a Golem agent: an RFC 9562 version 8 UUID that Golem issues. Its first
   * 32 bits are the agent type's type ID. It holds no component and no environment;
   * an agent ID names an agent within one environment.
   */
  export type AgentId = {
    uuid: Uuid;
  };
  /**
   * The owner whose oplog records an invocation
   */
  export type InvocationOwner =
  /** An agent. A tool invocation is owned by the agent of its external-tool owner. */
  {
    tag: 'agent'
    val: AgentId
  } |
  /** A tool. The runtime does not produce this case yet. */
  {
    tag: 'tool'
    val: string
  };
  /**
   * Identifies one invocation. With an agent owner, its text form is `<agent>.<uuid>`, where `<agent>` is the owner's agent ID as a UUID.
   */
  export type InvocationId = {
    owner: InvocationOwner;
    id: Uuid;
  };
  /**
   * Represents a Golem account
   */
  export type AccountId = {
    uuid: Uuid;
  };
  /**
   * Represents a Golem permission card
   */
  export type CardId = {
    uuid: Uuid;
  };
  /**
   * An index into the persistent log storing all performed operations of an agent
   */
  export type OplogIndex = bigint;
  /**
   * A promise ID is a value that can be passed to an external Golem API to
   * complete that promise from an arbitrary external source, while Golem
   * agents can await for this completion.
   */
  export type PromiseId = {
    agentId: AgentId;
    /**
     * Fingerprint of the agent incarnation that created the promise. A deleted and
     * re-created agent keeps its agent ID but gets a new fingerprint, so the promise IDs
     * of the deleted incarnation do not reach the new one.
     */
    fingerprint: Uuid;
    oplogIdx: OplogIndex;
  };
  /**
   * A named type definition inside a `schema-graph`.
   * The def itself does not carry metadata; metadata lives on the
   * referenced `schema-type-node` so there is one source of truth for
   * docs / aliases / examples / deprecation / role on each type.
   */
  export type SchemaTypeDef = {
    /** Stable identifier; unique within the enclosing graph. */
    id: TypeId;
    /** Optional human-readable qualified name (display only). */
    name?: string;
    /** Index into the enclosing graph's `type-nodes` for this def's body. */
    body: TypeNodeIndex;
  };
  /**
   * Open registry; unknown roles fall back to structural handling.
   */
  export type Role =
  /** `list<variant<…>>` whose elements are interchangeable modalities. */
  {
    tag: 'multimodal'
  } |
  /** `variant { inline: text, url: url }` ergonomic unstructured-text wrapper. */
  {
    tag: 'unstructured-text'
  } |
  /** `variant { inline: binary, url: url }` ergonomic unstructured-binary wrapper. */
  {
    tag: 'unstructured-binary'
  } |
  /** Reserved for the standard A2A multimodal value. */
  {
    tag: 'standard-multimodal'
  } |
  /** Reserved for the standard A2A task-update value. */
  {
    tag: 'task-update'
  } |
  /** Any other producer-defined role, preserved verbatim. */
  {
    tag: 'other'
    val: string
  };
  /**
   * Typed metadata envelope. Holds non-validation, non-rendering-critical
   * information (docs, aliases, examples, deprecation, role). Per-scalar
   * validation constraints live on the relevant scalar's typed substructure,
   * not here.
   */
  export type MetadataEnvelope = {
    doc?: string;
    aliases: string[];
    /**
     * Canonical-encoded example values (JSON strings). Empty = no examples.
     * Kept as strings so metadata is self-contained on the type side and
     * does not have to cross-reference an accompanying value tree.
     */
    examples: string[];
    /** Deprecation message; `none` means not deprecated. */
    deprecated?: string;
    /** Optional role annotation tagging a type with a consumer-facing intent. */
    role?: Role;
  };
  export type NamedFieldType = {
    name: string;
    body: TypeNodeIndex;
    metadata: MetadataEnvelope;
  };
  export type VariantCaseType = {
    name: string;
    payload?: TypeNodeIndex;
    metadata: MetadataEnvelope;
  };
  export type FixedListSpec = {
    element: TypeNodeIndex;
    length: number;
  };
  /**
   * Map key types are restricted to primitives. Enforced at schema
   * construction time, not by the WIT type itself.
   */
  export type MapSpec = {
    key: TypeNodeIndex;
    value: TypeNodeIndex;
  };
  export type ResultSpec = {
    ok?: TypeNodeIndex;
    err?: TypeNodeIndex;
  };
  /**
   * --- Numeric restrictions ---
   * A numeric bound usable across every numeric representation. Float bounds
   * carry canonical IEEE-754 `f64` bits (NaN/inf rejected, -0.0 normalized);
   * comparisons decode the bits to `f64` and compare numerically.
   */
  export type NumericBound =
  {
    tag: 'signed'
    val: bigint
  } |
  {
    tag: 'unsigned'
    val: bigint
  } |
  {
    tag: 'float-bits'
    val: bigint
  };
  /**
   * Inline numeric refinement. `none` on a numeric type means unconstrained
   * (the common case). The empty restriction set is never encoded as `some`:
   * producers normalize it to `none`, decoders normalize a decoded empty to
   * `none`. `unit` is schema/help metadata only.
   */
  export type NumericRestrictions = {
    min?: NumericBound;
    max?: NumericBound;
    unit?: string;
  };
  /**
   * --- Text / Binary restrictions ---
   */
  export type TextRestrictions = {
    /** Optional set of allowed BCP-47 language codes. `none` = unrestricted. */
    languages?: string[];
    minLength?: number;
    maxLength?: number;
    regex?: string;
  };
  export type BinaryRestrictions = {
    /** Optional set of allowed MIME types. `none` = unrestricted. */
    mimeTypes?: string[];
    minBytes?: number;
    maxBytes?: number;
  };
  /**
   * --- Path ---
   */
  export type PathDirection = "input" | "output" | "in-out";
  export type PathKind = "file" | "directory" | "any";
  export type PathSpec = {
    direction: PathDirection;
    kind: PathKind;
    allowedMimeTypes?: string[];
    allowedExtensions?: string[];
  };
  /**
   * --- URL ---
   */
  export type UrlRestrictions = {
    allowedSchemes?: string[];
    allowedHosts?: string[];
  };
  /**
   * --- Quantity ---
   * Fixed-point decimal value with unit: numeric value = `mantissa * 10^(-scale)`.
   * `unit` is a free-form string at the value level; the schema's
   * `quantity-spec` constrains the accepted set.
   */
  export type QuantityValue = {
    mantissa: bigint;
    scale: number;
    unit: string;
  };
  export type QuantitySpec = {
    /** Canonical base unit (e.g., `"kg"`, `"m"`, `"s"`, `"B"`). */
    baseUnit: string;
    /** Suffixes accepted on input and rendered on output (e.g., `["kg","g","mg"]`). */
    allowedSuffixes: string[];
    /** Optional inclusive range, expressed in canonical fixed-point form. */
    min?: QuantityValue;
    max?: QuantityValue;
  };
  export type FieldDiscriminator = {
    fieldName: string;
    /** Optional required literal value for the field. */
    literal?: string;
  };
  /**
   * How the decoder identifies that a value belongs to a given union branch.
   */
  export type DiscriminatorRule =
  /** String value starts with this prefix (e.g. `"ssh://"`). */
  {
    tag: 'prefix'
    val: string
  } |
  /** String value ends with this suffix (e.g. `".tar.gz"`). */
  {
    tag: 'suffix'
    val: string
  } |
  /** String value contains this substring. */
  {
    tag: 'contains'
    val: string
  } |
  /**
   * String value has a match for this regex in the implementation's
   * regex dialect. The pattern must include anchors when whole-string
   * matching is required.
   */
  {
    tag: 'regex'
    val: string
  } |
  /**
   * Record-shaped value where the named field is present, and — if
   * `literal` is set — has the given literal string value. The common
   * JSON-discriminated-object case (`{"kind":"circle",…}`) is
   * `field-equals { field-name: "kind", literal: some("circle") }`.
   */
  {
    tag: 'field-equals'
    val: FieldDiscriminator
  } |
  /** Record-shaped value where the named field is absent. */
  {
    tag: 'field-absent'
    val: string
  };
  export type UnionBranch = {
    /**
     * Logical branch name. Carried in `union-value.tag` after the
     * decoder resolves the branch; used by renderers, codegen, docs.
     */
    tag: string;
    /**
     * Branch body type. Any schema type compatible with the
     * discriminator rule (see schema-construction validation above).
     */
    body: TypeNodeIndex;
    /** Rule the decoder uses to pick this branch from a raw value. */
    discriminator: DiscriminatorRule;
    metadata: MetadataEnvelope;
  };
  /**
   * --- Discriminated union ---
   * Inferred-tag sum. Each branch declares a rule that the decoder uses to
   * identify values belonging to that branch from the raw underlying value.
   * Portable schema-construction contract:
   *   - branch `tag`s are unique within the union,
   *   - string-pattern discriminators (`prefix` / `suffix` / `contains` /
   *     `regex`) require a branch body whose canonical raw JSON
   *     representation is a string (`string-type`, `url-type`, `path-type`,
   *     or a `ref` resolving to one),
   *   - `field-equals` requires a record-shaped branch body that declares
   *     the referenced field; a literal additionally requires that field to
   *     have a canonical raw JSON string representation,
   *   - `field-absent` requires a record-shaped branch body that does not
   *     declare the referenced field,
   *   - byte-identical regex text is rejected first as duplicate syntax,
   *     without making a semantic claim about the regex language,
   *   - every remaining pair of discriminator rules is classified as
   *     overlapping, disjoint, or indeterminate. Overlapping pairs are rejected;
   *     disjoint and indeterminate pairs are accepted. Runtime decoders
   *     still reject a raw value that matches multiple accepted branches.
   * The canonical pair classification is symmetric and based only on the
   * raw discriminator rules; branch body schemas do not refine it:
   *   - two prefixes overlap exactly when either prefixes the other,
   *   - two suffixes overlap exactly when either suffixes the other,
   *   - every prefix/suffix, prefix/contains, suffix/contains, and
   *     contains/contains pair overlaps,
   *   - a string-pattern rule and a record-shaped rule are disjoint because
   *     a raw JSON value cannot be both a string and an object,
   *   - field-equals rules on different fields overlap; on the same field
   *     they are disjoint only when both literals are present and differ,
   *   - every pair of field-absent rules overlaps,
   *   - field-equals and field-absent are disjoint on the same field and
   *     overlap on different fields,
   *   - after the duplicate-syntax check above, every pair containing a
   *     regex and another string-pattern rule is indeterminate and accepted.
   *     No portable semantic regex-overlap analysis is attempted because SDK
   *     regex dialects differ.
   */
  export type UnionSpec = {
    branches: UnionBranch[];
  };
  /**
   * --- Capability nodes ---
   */
  export type SecretSpec = {
    /** Revealed payload type carried by this secret handle. */
    inner: TypeNodeIndex;
    /** Optional categorisation (e.g., `"api-key"`, `"oauth-token"`). */
    category?: string;
  };
  export type QuotaTokenSpec = {
    /**
     * Resource name this token covers (e.g., declared in the agent manifest).
     * `none` = any resource permitted.
     */
    resourceName?: string;
  };
  export type PermissionCardSpec = {
    /**
     * `true` = polymorphic (carries slot variables in owner / resource-id),
     * `false` = monomorphic. Structural metadata only; authority lives in
     * the card store, not in the schema spec.
     */
    polymorphic: boolean;
  };
  /**
   * The structural body of a `schema-type-node`.
   * Closed sum types come in two shapes that differ by how the decoder
   * learns which branch a value belongs to:
   *   - `variant-type` is a **carried-tag** sum: the value explicitly
   *     carries its case (`variant-value.case` index). Zero-inference
   *     decoding. Natural mapping for language-level algebraic data types
   *     (Rust `enum`, Scala `sealed trait`, WIT `variant`, etc.).
   *   - `union-type` is an **inferred-tag** sum: the value does not carry
   *     its tag. Each branch declares a `discriminator-rule` (prefix /
   *     suffix / contains / regex on string-shaped bodies, or
   *     field-equals / field-absent on record-shaped bodies) and the
   *     decoder picks the branch whose rule matches the raw value.
   *     Natural mapping for inputs where the producer writes an unadorned
   *     value (a URL whose scheme picks the handler, a JSON object whose
   *     `"kind"` field picks the variant, an MCP content block whose
   *     `"type"` field picks the part shape, …).
   */
  export type SchemaTypeBody =
  /** --- Reference to a named definition in the same `schema-graph` --- */
  {
    tag: 'ref-type'
    val: DefIndex
  } |
  /** --- Primitives --- */
  {
    tag: 'bool-type'
  } |
  {
    tag: 's8-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 's16-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 's32-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 's64-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'u8-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'u16-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'u32-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'u64-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'f32-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'f64-type'
    val: NumericRestrictions | undefined
  } |
  {
    tag: 'char-type'
  } |
  {
    tag: 'string-type'
  } |
  /** --- Structural composites --- */
  {
    tag: 'record-type'
    val: NamedFieldType[]
  } |
  {
    tag: 'variant-type'
    val: VariantCaseType[]
  } |
  {
    tag: 'enum-type'
    val: string[]
  } |
  {
    tag: 'flags-type'
    val: string[]
  } |
  {
    tag: 'tuple-type'
    val: TypeNodeIndex[]
  } |
  {
    tag: 'list-type'
    val: TypeNodeIndex
  } |
  {
    tag: 'fixed-list-type'
    val: FixedListSpec
  } |
  {
    tag: 'map-type'
    val: MapSpec
  } |
  {
    tag: 'option-type'
    val: TypeNodeIndex
  } |
  {
    tag: 'result-type'
    val: ResultSpec
  } |
  /** --- Rich semantic types --- */
  {
    tag: 'text-type'
    val: TextRestrictions
  } |
  {
    tag: 'binary-type'
    val: BinaryRestrictions
  } |
  {
    tag: 'path-type'
    val: PathSpec
  } |
  {
    tag: 'url-type'
    val: UrlRestrictions
  } |
  {
    tag: 'uuid-type'
  } |
  {
    tag: 'json-type'
  } |
  {
    tag: 'datetime-type'
  } |
  {
    tag: 'duration-type'
  } |
  {
    tag: 'quantity-type'
    val: QuantitySpec
  } |
  /** --- Discriminated union (closed, inferred-tag) --- */
  {
    tag: 'union-type'
    val: UnionSpec
  } |
  /** --- Capability nodes --- */
  {
    tag: 'secret-type'
    val: SecretSpec
  } |
  {
    tag: 'quota-token-type'
    val: QuotaTokenSpec
  } |
  {
    tag: 'permission-card-type'
    val: PermissionCardSpec
  } |
  /** --- WASI P3 stubs (parseable only; no semantics yet) --- */
  {
    tag: 'future-type'
    val: TypeNodeIndex | undefined
  } |
  {
    tag: 'stream-type'
    val: TypeNodeIndex | undefined
  };
  /**
   * ============================================================
   * Schema type
   * ============================================================
   * One node in a `schema-graph`. Carries the type body and a per-node
   * metadata envelope (docs, aliases, examples, deprecation, role).
   * Recursive positions reference other nodes (or named definitions) by
   * index inside the body.
   */
  export type SchemaTypeNode = {
    body: SchemaTypeBody;
    metadata: MetadataEnvelope;
  };
  /**
   * ============================================================
   * Schema graph (self-contained type carrier)
   * ============================================================
   * A self-contained schema graph. Anywhere a schema travels with a value
   * (typed pair, oplog `custom` payload, REST/RPC envelope, public oplog
   * rendering), the payload owns its own `schema-graph` — there is no
   * implicit external registry that consumers must look up.
   */
  export type SchemaGraph = {
    /**
     * All schema-type nodes used in this graph. Reachable from `root`
     * directly (anonymous types) or transitively via `defs`.
     */
    typeNodes: SchemaTypeNode[];
    /**
     * Named type definitions in this graph. Indices into this list are
     * the targets of `schema-type-node::ref-type`. Ordering is
     * deterministic (sorted by `id`).
     */
    defs: SchemaTypeDef[];
    /** Index into `type-nodes` of the root schema type. */
    root: TypeNodeIndex;
  };
  export type VariantValuePayload = {
    case_: number;
    payload?: ValueNodeIndex;
  };
  export type MapEntry = {
    key: ValueNodeIndex;
    value: ValueNodeIndex;
  };
  /**
   * Result payload: exactly one of `ok-value` / `err-value` is set. Each
   * inner option allows `result<_, _>` cases whose ok/err type is unit (no
   * payload).
   */
  export type ResultValuePayload =
  {
    tag: 'ok-value'
    val: ValueNodeIndex | undefined
  } |
  {
    tag: 'err-value'
    val: ValueNodeIndex | undefined
  };
  export type TextValuePayload = {
    text: string;
    /** BCP-47 language tag, when known. */
    language?: string;
  };
  export type BinaryValuePayload = {
    bytes: Uint8Array;
    mimeType?: string;
  };
  /**
   * Signed duration as total nanoseconds.
   */
  export type DurationValuePayload = {
    nanoseconds: bigint;
  };
  export type UnionValuePayload = {
    /**
     * Tag of the branch the decoder resolved, matching one of the
     * `union-spec::branches[*].tag` values. Carried so receivers do not
     * have to re-run discriminator rules to know which branch was
     * matched; encoders must ensure it agrees with the body.
     */
    tag: string;
    /**
     * Underlying value. Its shape matches the resolved branch's body
     * type and (by construction) satisfies the branch's discriminator
     * rule.
     */
    body: ValueNodeIndex;
  };
  export type SchemaValueNode =
  /** Primitives */
  {
    tag: 'bool-value'
    val: boolean
  } |
  {
    tag: 's8-value'
    val: number
  } |
  {
    tag: 's16-value'
    val: number
  } |
  {
    tag: 's32-value'
    val: number
  } |
  {
    tag: 's64-value'
    val: bigint
  } |
  {
    tag: 'u8-value'
    val: number
  } |
  {
    tag: 'u16-value'
    val: number
  } |
  {
    tag: 'u32-value'
    val: number
  } |
  {
    tag: 'u64-value'
    val: bigint
  } |
  {
    tag: 'f32-value'
    val: number
  } |
  {
    tag: 'f64-value'
    val: number
  } |
  {
    tag: 'char-value'
    val: string
  } |
  {
    tag: 'string-value'
    val: string
  } |
  /** Structural composites */
  {
    tag: 'record-value'
    val: ValueNodeIndex[]
  } |
  {
    tag: 'variant-value'
    val: VariantValuePayload
  } |
  {
    tag: 'enum-value'
    val: number
  } |
  {
    tag: 'flags-value'
    val: boolean[]
  } |
  {
    tag: 'tuple-value'
    val: ValueNodeIndex[]
  } |
  {
    tag: 'list-value'
    val: ValueNodeIndex[]
  } |
  {
    tag: 'fixed-list-value'
    val: ValueNodeIndex[]
  } |
  {
    tag: 'map-value'
    val: MapEntry[]
  } |
  {
    tag: 'option-value'
    val: ValueNodeIndex | undefined
  } |
  {
    tag: 'result-value'
    val: ResultValuePayload
  } |
  /** Rich semantic */
  {
    tag: 'text-value'
    val: TextValuePayload
  } |
  {
    tag: 'binary-value'
    val: BinaryValuePayload
  } |
  {
    tag: 'path-value'
    val: string
  } |
  {
    tag: 'url-value'
    val: string
  } |
  {
    tag: 'uuid-value'
    val: Uuid
  } |
  /** JSON text; accepts every JSON top-level value. */
  {
    tag: 'json-value'
    val: string
  } |
  {
    tag: 'datetime-value'
    val: Datetime
  } |
  {
    tag: 'duration-value'
    val: DurationValuePayload
  } |
  {
    tag: 'quantity-value-node'
    val: QuantityValue
  } |
  /** Discriminated union: tag is matched against schema branches. */
  {
    tag: 'union-value'
    val: UnionValuePayload
  } |
  /** Capability nodes */
  {
    tag: 'secret-value'
    val: Secret
  } |
  {
    tag: 'quota-token-handle'
    val: QuotaToken
  } |
  {
    tag: 'permission-card-handle'
    val: PermissionCard
  } |
  {
    tag: 'stream-value'
    val: SchemaValueStream
  };
  /**
   * ============================================================
   * Schema value (always paired with a schema-graph)
   * ============================================================
   * A flat schema-value tree. Always travels paired with a `schema-graph`
   * (see `typed-schema-value`). Indices refer to entries in `value-nodes`
   * within this same tree.
   * The value tree is structurally driven by the schema: record-value
   * payload order matches the schema's field order, variant-value carries a
   * case index, enum-value carries a case index, union-value carries the
   * discriminator's literal tag. The value side does not redundantly carry
   * field names, case names, or named-ref identifiers — those come from the
   * schema.
   */
  export type SchemaValueTree = {
    valueNodes: SchemaValueNode[];
    root: ValueNodeIndex;
  };
  /**
   * ============================================================
   * Wire carriers
   * ============================================================
   * A typed value: a self-contained schema graph paired with a value tree
   * built against that schema.
   */
  export type TypedSchemaValue = {
    graph: SchemaGraph;
    value: SchemaValueTree;
  };
  /**
   * The producer's failure, independent of a reader dropping its stream.
   */
  export type StreamError =
  {
    tag: 'failed'
    val: TypedSchemaValue
  } |
  {
    tag: 'trapped'
    val: string
  } |
  /** An invocation cancellation request was recorded and honoured. */
  {
    tag: 'cancelled'
  } |
  /** The producing invocation completed with its writer still open. */
  {
    tag: 'abandoned'
  } |
  {
    tag: 'interrupted'
    val: string
  } |
  {
    tag: 'resource-exhausted'
    val: string
  };
  export type StreamOutcome = Result<void, StreamError>;
  /**
   * A declared tool failure shared by invocation and oplog interfaces.
   */
  export type CustomToolError = {
    /** The selected declared error-case name, independent of payload shape. */
    name: string;
    /** Unit for a payloadless error; otherwise the declared payload type. */
    payload: TypedSchemaValue;
  };
  export type ToolError =
  {
    tag: 'invalid-tool-name'
    val: string
  } |
  {
    tag: 'invalid-command-path'
    val: string[]
  } |
  {
    tag: 'invalid-input'
    val: string
  } |
  {
    tag: 'constraint-violation'
    val: string
  } |
  /** The returned value does not match the body's declared result schema. */
  {
    tag: 'invalid-result'
    val: string
  } |
  /** Consumers preserve unfamiliar names and typed payloads when forwarding. */
  {
    tag: 'custom-error'
    val: CustomToolError
  } |
  /** The body cooperatively ended after its own committed cancellation request. */
  {
    tag: 'cancelled'
  };
  /**
   * Agent-level failures returned by an agent export.
   */
  export type AgentError =
  {
    tag: 'invalid-input'
    val: string
  } |
  {
    tag: 'invalid-method'
    val: string
  } |
  {
    tag: 'invalid-type'
    val: string
  } |
  {
    tag: 'invalid-agent-id'
    val: string
  } |
  {
    tag: 'custom-error'
    val: TypedSchemaValue
  } |
  /**
   * The invocation ended early because a cancel request reached it
   * (`invocation-context.cancel-requested`).
   */
  {
    tag: 'cancelled'
  };
  /**
   * Failures of an agent or tool RPC operation, including its remote outcome.
   */
  export type RpcError =
  {
    tag: 'protocol-error'
    val: string
  } |
  {
    tag: 'denied'
    val: string
  } |
  {
    tag: 'not-found'
    val: string
  } |
  {
    tag: 'remote-internal-error'
    val: string
  } |
  {
    tag: 'remote-agent-error'
    val: AgentError
  } |
  {
    tag: 'remote-tool-error'
    val: ToolError
  } |
  /** A keyed create found an agent that already has the key. */
  {
    tag: 'conflict'
    val: string
  } |
  /**
   * The invocation was withdrawn before starting, ended early because a
   * cancel request reached it, or explicit nested-call cancellation won
   * terminal arbitration.
   */
  {
    tag: 'cancelled'
    val: string
  } |
  /**
   * The call would wait for an invocation of its target that it descends
   * from. The call was refused or ended before it started.
   */
  {
    tag: 'reentrant-call'
    val: string
  } |
  /**
   * A filesystem-capable input or output attachment exceeded the
   * configured per-direction retained-byte limit.
   */
  {
    tag: 'resource-exhausted'
    val: string
  };
  /**
   * The successful structured output of an accepted invocation, independent
   * of its attachments. Failures are returned through rpc-error. A value has
   * no schema: its reader knows the declared result of the agent method or
   * the tool command, or discovers it.
   */
  export type InvocationOutput =
  {
    tag: 'agent'
    val: SchemaValueTree | undefined
  } |
  /** `none` when the command declares no result. */
  {
    tag: 'tool'
    val: SchemaValueTree | undefined
  };
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}

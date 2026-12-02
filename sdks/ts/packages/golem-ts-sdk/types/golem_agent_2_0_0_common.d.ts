declare module 'golem:agent/common@2.0.0' {
  import * as golemCore200Http from 'golem:core/http@2.0.0';
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as wasiClocks030Types from 'wasi:clocks/types@0.3.0';
  export type SchemaGraph = golemCore200Types.SchemaGraph;
  export type TypeNodeIndex = golemCore200Types.TypeNodeIndex;
  export type TypedSchemaValue = golemCore200Types.TypedSchemaValue;
  export type SchemaValueTree = golemCore200Types.SchemaValueTree;
  export type MetadataEnvelope = golemCore200Types.MetadataEnvelope;
  export type AgentId = golemCore200Types.AgentId;
  export type AccountId = golemCore200Types.AccountId;
  export type EnvironmentId = golemCore200Types.EnvironmentId;
  export type Uuid = golemCore200Types.Uuid;
  export type Datetime = golemCore200Types.Datetime;
  export type HttpRouteMode = golemCore200Http.HttpRouteMode;
  export type DurableStreamRouteOptions = golemCore200Http.DurableStreamRouteOptions;
  export type ConcreteHttpMethod = golemCore200Http.HttpMethod;
  export type NeutralPathSegment = golemCore200Http.PathSegment;
  export type HeaderVariable = golemCore200Http.HeaderVariable;
  export type QueryVariable = golemCore200Http.QueryVariable;
  export type FileMapping = golemCore200Http.FileMapping;
  export type FileResponseHeader = golemCore200Http.FileResponseHeader;
  export type Duration = wasiClocks030Types.Duration;
  export type AgentMode = "durable" | "ephemeral";
  /**
   * One skill listed on the agent type's A2A Agent Card.
   */
  export type A2aSkill = {
    id: string;
    name: string;
    description?: string;
    tags: string[];
    examples: string[];
  };
  /**
   * The A2A handler declaration of an agent type.
   */
  export type A2aDetails = {
    /** Name of the method that handles A2A messages. */
    handler: string;
    /** Media types the handler accepts. Empty when not declared. */
    accepts: string[];
    /** Media types the handler produces. Empty when not declared. */
    produces: string[];
    skills: A2aSkill[];
  };
  export type AgentTypeKind = "regular" | "http-router";
  export type FieldSource =
  {
    tag: 'user-supplied'
  };
  export type NamedField = {
    name: string;
    source: FieldSource;
    /** Index into the owning agent-type / dependency `schema` graph. */
    schema: TypeNodeIndex;
    metadata: MetadataEnvelope;
  };
  /**
   * Ordered, named input parameters with per-field source annotation.
   */
  export type InputSchema =
  {
    tag: 'parameters'
    val: NamedField[]
  };
  /**
   * Output is either unit (no value) or a single value of the given type.
   */
  export type OutputSchema =
  {
    tag: 'unit'
  } |
  /** Index into the owning agent-type / dependency `schema` graph. */
  {
    tag: 'single'
    val: TypeNodeIndex
  };
  export type CachePolicy =
  {
    tag: 'no-cache'
  } |
  {
    tag: 'until-write'
  } |
  {
    tag: 'ttl'
    val: Duration
  };
  export type ReadOnlyConfig = {
    cachePolicy: CachePolicy;
  };
  export type AgentIdBindingDetails = {
    name: string;
  };
  export type AgentIdBinding =
  {
    tag: 'path'
    val: AgentIdBindingDetails
  } |
  {
    tag: 'query'
    val: AgentIdBindingDetails
  };
  export type CorsOptions = {
    allowedPatterns: string[];
  };
  export type HttpMethod =
  {
    tag: 'method'
    val: ConcreteHttpMethod
  } |
  {
    tag: 'any'
  };
  export type SystemVariable = "agent-type" | "agent-version";
  export type PathSegment =
  {
    tag: 'segment'
    val: NeutralPathSegment
  } |
  {
    tag: 'system-variable'
    val: SystemVariable
  };
  export type AuthDetails = {
    required: boolean;
  };
  export type HttpMountDetails = {
    pathPrefix: PathSegment[];
    authDetails?: AuthDetails;
    phantomAgent: boolean;
    agentIdBinding?: AgentIdBinding;
    createRoute?: PathSegment[];
    corsOptions: CorsOptions;
    webhookSuffix: PathSegment[];
    staticBindings: FileMapping[];
    filesystemBindings: FileMapping[];
    /** Additional response headers for files served by static-bindings or filesystem-bindings. */
    fileResponseHeaders: FileResponseHeader[];
    /** The name of a parameterless router method that returns the OpenAPI document as a string. */
    openapiProviderMethod?: string;
  };
  export type HttpEndpointDetails = {
    httpMethod: HttpMethod;
    pathSuffix: PathSegment[];
    headerVars: HeaderVariable[];
    queryVars: QueryVariable[];
    authDetails?: AuthDetails;
    corsOptions: CorsOptions;
    mode?: HttpRouteMode;
    durableStreams?: DurableStreamRouteOptions;
  };
  export type AgentMethod = {
    name: string;
    description: string;
    httpEndpoint: HttpEndpointDetails[];
    promptHint?: string;
    inputSchema: InputSchema;
    outputSchema: OutputSchema;
    readOnly?: ReadOnlyConfig;
  };
  /**
   * The (issuer, subject) pair of one principal. A reference is data: holding one grants
   * nothing. Two references name the same principal exactly when both strings are equal,
   * byte for byte.
   */
  export type PrincipalRef = {
    issuer: string;
    subject: string;
  };
  /**
   * A user, authenticated by a sign-in provider: the provider's pair.
   */
  export type UserPrincipal = {
    pair: PrincipalRef;
    /** The verified claims, as the JSON object that Golem received. */
    claims: string;
    authenticatedAt: Datetime;
  };
  export type AccountAuthentication = "api-token" | "bootstrap-token" | "sign-in";
  /**
   * An account: (Golem issuer, "account:<account-id>").
   */
  export type AccountPrincipal = {
    pair: PrincipalRef;
    accountId: AccountId;
    authentication: AccountAuthentication;
  };
  /**
   * An agent: (Golem issuer, "agent:<agent-id>/<fingerprint>").
   */
  export type AgentPrincipal = {
    pair: PrincipalRef;
    agentId: AgentId;
    agentType: string;
    environmentId: EnvironmentId;
  };
  /**
   * A tool: (Golem issuer, "tool:<environment-id>/<tool-name>").
   */
  export type ToolPrincipal = {
    pair: PrincipalRef;
    environmentId: EnvironmentId;
    toolName: string;
  };
  /**
   * One identity, as Golem verified it. Every kind except anonymous has a pair.
   */
  export type Principal =
  {
    tag: 'user'
    val: UserPrincipal
  } |
  {
    tag: 'account'
    val: AccountPrincipal
  } |
  {
    tag: 'agent'
    val: AgentPrincipal
  } |
  {
    tag: 'tool'
    val: ToolPrincipal
  } |
  {
    tag: 'anonymous'
  };
  /**
   * A token that the request presented, and the reference of its maker. It never holds the
   * token's value.
   */
  export type TokenProvenance = {
    id: Uuid;
    maker?: PrincipalRef;
  };
  /**
   * The principals that caused an invocation, and the tokens presented at the entry point.
   */
  export type Caller = {
    /** The principal at the root of the call tree. */
    original: Principal;
    /** The principal that made this call. */
    immediate: Principal;
    tokens: TokenProvenance[];
  };
  export type AgentConstructor = {
    name?: string;
    description: string;
    promptHint?: string;
    inputSchema: InputSchema;
  };
  /**
   * Dependent agent type. All schema roots inside it resolve against its own
   * `schema`, not against the parent agent-type's graph.
   */
  export type AgentDependency = {
    typeName: string;
    description?: string;
    schema: SchemaGraph;
    constructor: AgentConstructor;
    methods: AgentMethod[];
  };
  export type SnapshottingConfig =
  {
    tag: 'default'
  } |
  /** current default in the server */
  {
    tag: 'periodic'
    val: Duration
  } |
  {
    tag: 'every-n-invocation'
    val: number
  };
  export type Snapshotting =
  {
    tag: 'disabled'
  } |
  {
    tag: 'enabled'
    val: SnapshottingConfig
  };
  export type AgentConfigSource = "local" | "secret";
  export type AgentConfigDeclaration = {
    source: AgentConfigSource;
    path: string[];
    /** Index into the owning agent-type `schema` graph. */
    valueType: TypeNodeIndex;
    /** Static data in the declared value type. Absence differs from an option-none value. */
    defaultValue?: SchemaValueTree;
  };
  /**
   * Full agent type declaration.
   * `schema` is the per-agent type-node pool. Constructor / method / config
   * schema roots below are `type-node-index` values into `schema`. The
   * `schema.root` field is a structurally-required placeholder and is not the
   * semantic root of the agent type.
   */
  export type AgentType = {
    typeName: string;
    kind: AgentTypeKind;
    description: string;
    sourceLanguage: string;
    schema: SchemaGraph;
    constructor: AgentConstructor;
    methods: AgentMethod[];
    dependencies: AgentDependency[];
    mode: AgentMode;
    /**
     * Whether the agent starts an invocation only while it is idle. A serial agent runs one
     * invocation at a time; a non-serial agent admits invocations while others wait.
     */
    serial: boolean;
    httpMount?: HttpMountDetails;
    snapshotting: Snapshotting;
    config: AgentConfigDeclaration[];
    /** The agent type's A2A handler. Present only when the type declares one. */
    a2a?: A2aDetails;
  };
  /**
   * An agent type deployed in the current environment
   */
  export type RegisteredAgentType = {
    agentType: AgentType;
  };
  export type TypedAgentConfigValue = {
    path: string[];
    value: TypedSchemaValue;
  };
  /**
   * Agent-level failures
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
}

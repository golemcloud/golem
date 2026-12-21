/**
 * @since 1.5.0
 */
import { Context, Schema } from "effect"
import type * as AgentCommon from "golem:agent/common@2.0.0"
import { witPrincipalAnnotationKey } from "./WitTypes.js"

/**
 * Identity of an authenticated agent caller. Mirrors the WIT
 * `golem:agent/common@2.0.0` `principal` discriminated union.
 *
 * Re-exported here so users of `effect-golem` do not need to import the
 * ambient `golem:agent/common@2.0.0` module directly. (Named
 * `PrincipalValue` to avoid a clash with the {@link Principal} service
 * class below — `yield* Principal` returns a `PrincipalValue`.)
 *
 * @since 1.5.0
 * @category models
 */
export type PrincipalValue = AgentCommon.Principal

/**
 * OIDC-authenticated principal variant of {@link PrincipalValue}.
 *
 * @since 1.5.0
 * @category models
 */
export type OidcPrincipal = AgentCommon.OidcPrincipal

/**
 * Agent-to-agent principal variant of {@link PrincipalValue}.
 *
 * @since 1.5.0
 * @category models
 */
export type AgentPrincipal = AgentCommon.AgentPrincipal

/**
 * Golem-user principal variant of {@link PrincipalValue}.
 *
 * @since 1.5.0
 * @category models
 */
export type GolemUserPrincipal = AgentCommon.GolemUserPrincipal

declare const principalSchemaBrand: unique symbol

/** Type-level marker used to recognize host-injected principal parameters. @since 1.6.0 @category models */
export interface PrincipalInputSchema extends Schema.Schema<PrincipalValue> {
  readonly [principalSchemaBrand]: true
}

/** Schema for principals as ordinary values and auto-injected agent inputs. @since 1.6.0 @category schemas */
export const PrincipalSchema: PrincipalInputSchema = Schema.declare(
  (value): value is PrincipalValue => {
    if (typeof value !== "object" || value === null || !("tag" in value)) return false
    const tag = (value as { readonly tag: unknown }).tag
    return tag === "oidc" || tag === "agent" || tag === "golem-user" || tag === "anonymous"
  },
).pipe(Schema.annotate({ [witPrincipalAnnotationKey]: true })) as unknown as PrincipalInputSchema

/**
 * Effect service exposing the active {@link Principal}.
 *
 * The framework provides this service automatically at the dispatch
 * boundary:
 *
 * - inside an agent's `impl` (constructor) effect it resolves to the
 *   principal the host passed to `agent-guest.guest.initialize`;
 * - inside a method handler it resolves to the principal the host
 *   passed to `agent-guest.guest.invoke` for that specific call (which
 *   may differ from the initialize-time principal, e.g. when other
 *   callers reach a durable agent instance).
 *
 * The dispatcher always provides this service before running user code,
 * so depending on it from inside an agent never leaks into the public
 * `R` slot of method/constructor signatures. In tests that bypass the
 * dispatcher you must provide it explicitly with
 * `Effect.provideService(Principal, …)`.
 *
 * **Example**
 *
 * ```ts
 * impl: () =>
 *   Effect.gen(function* () {
 *     const owner = yield* Principal
 *     return {
 *       whoCalled: () =>
 *         Effect.gen(function* () {
 *           const caller = yield* Principal
 *           return caller.tag
 *         }),
 *     }
 *   })
 * ```
 *
 * @since 1.5.0
 * @category host services
 */
export class Principal extends Context.Service<Principal, AgentCommon.Principal>()(
  "effect-golem/Principal",
) {}
/** Actor caller principal; retains the agent discriminant. @since 1.6.0 @category models */
export type { AgentPrincipal as ActorPrincipal } from "./Principal.js"

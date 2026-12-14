import { Config, Context, Effect, Layer, Redacted, Schema } from "effect"
import { FetchHttpClient, HttpClient, HttpClientRequest, HttpClientResponse } from "effect/http"
import type { LinearIssue } from "../domain/Inputs.ts"

export class LinearError
  extends Schema.TaggedError<LinearError, { readonly brand: unique symbol }>()("LinearError", {
    reason: Schema.String
  })
{}

const Relation = Schema.Struct({ type: Schema.String })

const IssuesPage = Schema.Struct({
  errors: Schema.optional(Schema.Array(Schema.Struct({ message: Schema.String }))),
  data: Schema.NullOr(Schema.Struct({
    issues: Schema.Struct({
      nodes: Schema.Array(Schema.Struct({
        identifier: Schema.String,
        title: Schema.String,
        state: Schema.Struct({ name: Schema.String, type: Schema.String }),
        project: Schema.NullOr(Schema.Struct({ name: Schema.String, slugId: Schema.String })),
        relations: Schema.Struct({
          nodes: Schema.Array(
            Schema.Struct({
              ...Relation.fields,
              relatedIssue: Schema.Struct({ identifier: Schema.String })
            })
          )
        }),
        inverseRelations: Schema.Struct({
          nodes: Schema.Array(
            Schema.Struct({
              ...Relation.fields,
              issue: Schema.Struct({ identifier: Schema.String })
            })
          )
        })
      })),
      pageInfo: Schema.Struct({
        hasNextPage: Schema.Boolean,
        endCursor: Schema.NullOr(Schema.String)
      })
    })
  }))
})

const issuesQuery =
  `query($team:String!,$after:String){ issues(first:50, after:$after, filter:{ team:{ key:{ eq:$team } } }){
  nodes{ identifier title state{ name type } project{ name slugId }
    relations(first:50){ nodes{ type relatedIssue{ identifier } } }
    inverseRelations(first:50){ nodes{ type issue{ identifier } } } }
  pageInfo{ hasNextPage endCursor } } }`

export class Linear extends Context.Service<Linear, {
  // Every issue of the team, keyed by its identifier, such as "GOL-1281".
  issues(team: string): Effect.Effect<Record<string, LinearIssue>, LinearError>
}>()("pr-dashboard/sources/Linear") {
  static readonly layer = Layer.effect(
    Linear,
    Effect.gen(function*() {
      const apiKey = yield* Config.Redacted("LINEAR_API_KEY")
      const client = (yield* HttpClient.HttpClient).pipe(HttpClient.filterStatusOk)

      type IssuesConnection = NonNullable<typeof IssuesPage.Type["data"]>["issues"]
      const page = (
        team: string,
        after: string | null
      ): Effect.Effect<IssuesConnection, LinearError> =>
        HttpClientRequest.post("https://api.linear.app/graphql").pipe(
          HttpClientRequest.setHeader("authorization", Redacted.value(apiKey)),
          HttpClientRequest.bodyJsonUnsafe({ query: issuesQuery, variables: { team, after } }),
          client.execute,
          Effect.flatMap(HttpClientResponse.schemaBodyJson(IssuesPage)),
          Effect.mapError((cause) => new LinearError({ reason: cause.message })),
          Effect.flatMap((response) =>
            response.data === null || (response.errors?.length ?? 0) > 0
              ? Effect.fail(
                new LinearError({
                  reason: (response.errors ?? []).map((e) => e.message).join("; ") || "no data"
                })
              )
              : Effect.succeed(response.data.issues)
          )
        )

      const issues = Effect.fn("Linear.issues")(function*(team: string) {
        const out: Record<string, LinearIssue> = {}
        let after: string | null = null
        for (;;) {
          const result: IssuesConnection = yield* page(team, after)
          for (const i of result.nodes) {
            out[i.identifier] = {
              id: i.identifier,
              title: i.title,
              status: i.state.name,
              statusType: i.state.type,
              project: i.project?.name ?? null,
              projectSlug: i.project?.slugId ?? null,
              blocks: i.relations.nodes.filter((r) => r.type === "blocks").map((r) =>
                r.relatedIssue.identifier
              ).sort(),
              blockedBy: i.inverseRelations.nodes.filter((r) => r.type === "blocks").map((r) =>
                r.issue.identifier
              ).sort()
            }
          }
          if (!result.pageInfo.hasNextPage) return out
          after = result.pageInfo.endCursor
        }
      })

      return Linear.of({ issues })
    })
  ).pipe(Layer.provide(FetchHttpClient.layer))
}

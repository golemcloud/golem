import { Config, Context, Effect, Layer, Option, Redacted, Schema } from "effect"
import {
  FetchHttpClient,
  HttpClient,
  type HttpClientError,
  HttpClientRequest,
  HttpClientResponse
} from "effect/http"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { PrFile, PullRequestDetails } from "../domain/Inputs.ts"

export class GitHubError
  extends Schema.TaggedError<GitHubError, { readonly brand: unique symbol }>()("GitHubError", {
    reason: Schema.String
  })
{}

export const OpenPr = Schema.Struct({
  number: Schema.Int,
  updatedAt: Schema.String,
  headRefOid: Schema.String
})
export type OpenPr = typeof OpenPr.Type

const GraphQlErrors = Schema.optional(Schema.Array(Schema.Struct({ message: Schema.String })))

const ListResponse = Schema.Struct({
  errors: GraphQlErrors,
  data: Schema.NullOr(Schema.Struct({
    repository: Schema.Struct({
      pullRequests: Schema.Struct({
        nodes: Schema.Array(OpenPr),
        pageInfo: Schema.Struct({
          hasNextPage: Schema.Boolean,
          endCursor: Schema.NullOr(Schema.String)
        })
      })
    })
  }))
})

const DetailsResponse = Schema.Struct({
  errors: GraphQlErrors,
  data: Schema.NullOr(
    Schema.Struct({ repository: Schema.Struct({ pullRequest: PullRequestDetails }) })
  )
})

const FilesPage = Schema.Array(
  Schema.Struct({ filename: Schema.String, additions: Schema.Int, deletions: Schema.Int })
)

const listQuery =
  `query($org:String!,$repo:String!,$after:String){ repository(owner:$org,name:$repo){
  pullRequests(states:OPEN, first:100, after:$after){ nodes{ number updatedAt headRefOid } pageInfo{ hasNextPage endCursor } } } }`

// The same fields the prototype's fetch script read, in the shape of PullRequestDetails.
const detailsQuery =
  `query($org:String!,$repo:String!,$n:Int!){ repository(owner:$org,name:$repo){ pullRequest(number:$n){
  number title body isDraft url createdAt updatedAt baseRefName headRefName mergeStateStatus additions deletions author{login}
  commits(last:100){totalCount nodes{commit{oid committedDate statusCheckRollup{state}}}}
  reviews(first:100){nodes{author{login} state submittedAt commit{oid}}}
  reviewThreads(first:100){nodes{isResolved isOutdated comments(first:1){nodes{author{login} createdAt}}}}
  comments(first:100){nodes{author{login} createdAt}}
} } }`

// The open review threads of a PR, with the comment bodies, for the thread summary job.
export const ReviewThread = Schema.Struct({
  isResolved: Schema.Boolean,
  isOutdated: Schema.Boolean,
  path: Schema.String,
  comments: Schema.Struct({
    nodes: Schema.Array(Schema.Struct({
      author: Schema.NullOr(Schema.Struct({ login: Schema.String })),
      body: Schema.String
    }))
  })
})
export type ReviewThread = typeof ReviewThread.Type

const ThreadsResponse = Schema.Struct({
  errors: GraphQlErrors,
  data: Schema.NullOr(Schema.Struct({
    repository: Schema.Struct({
      pullRequest: Schema.Struct({
        reviewThreads: Schema.Struct({ nodes: Schema.Array(ReviewThread) })
      })
    })
  }))
})

const threadsQuery =
  `query($org:String!,$repo:String!,$n:Int!){ repository(owner:$org,name:$repo){ pullRequest(number:$n){
  reviewThreads(first:100){nodes{isResolved isOutdated path comments(first:20){nodes{author{login} body}}}}
} } }`

// Runs a GraphQL query and fails with the response's errors, if it has any.
const graphqlClient =
  (client: HttpClient.HttpClient.With<HttpClientError.HttpClientError | GitHubError>) =>
  <
    A extends {
      readonly errors?: ReadonlyArray<{ readonly message: string }> | undefined
      readonly data: unknown
    }
  >(
    schema: Schema.Codec<A, unknown>,
    query: string,
    variables: Record<string, unknown>
  ): Effect.Effect<A["data"], GitHubError> =>
    HttpClientRequest.post("/graphql").pipe(
      HttpClientRequest.bodyJsonUnsafe({ query, variables }),
      client.execute,
      Effect.flatMap(HttpClientResponse.schemaBodyJson(schema)),
      Effect.mapError((cause) => new GitHubError({ reason: cause.message })),
      Effect.flatMap((response) =>
        response.errors !== undefined && response.errors.length > 0
          ? Effect.fail(
            new GitHubError({ reason: response.errors.map((e) => e.message).join("; ") })
          )
          : Effect.succeed(response.data)
      )
    )

// The reads that only the inference jobs need: the diff and the open review threads.
const enrichmentReads = (
  authed: HttpClient.HttpClient.With<HttpClientError.HttpClientError | GitHubError>,
  graphql: ReturnType<typeof graphqlClient>,
  org: string
) => {
  const diff = (repo: string, number: number) =>
    authed.get(`/repos/${org}/${repo}/pulls/${number}`, {
      headers: { accept: "application/vnd.github.diff" }
    }).pipe(
      Effect.flatMap((response) => response.text),
      Effect.mapError((cause) => new GitHubError({ reason: cause.message }))
    )

  const openThreads = (repo: string, number: number) =>
    graphql(ThreadsResponse, threadsQuery, { org, repo, n: number }).pipe(
      Effect.map((data) =>
        (data?.repository.pullRequest.reviewThreads.nodes ?? []).filter((t) =>
          !t.isResolved && !t.isOutdated
        )
      )
    )

  return { diff, openThreads }
}

export class GitHub extends Context.Service<GitHub, {
  listOpen(repo: string): Effect.Effect<ReadonlyArray<OpenPr>, GitHubError>
  details(repo: string, number: number): Effect.Effect<PullRequestDetails, GitHubError>
  files(repo: string, number: number): Effect.Effect<ReadonlyArray<PrFile>, GitHubError>
  // The unified diff; GitHub refuses very large diffs, which fail.
  diff(repo: string, number: number): Effect.Effect<string, GitHubError>
  // Unresolved review threads on current code.
  openThreads(repo: string, number: number): Effect.Effect<ReadonlyArray<ReviewThread>, GitHubError>
}>()("pr-dashboard/sources/GitHub") {
  static readonly layer = Layer.effect(
    GitHub,
    Effect.gen(function*() {
      const fallback = yield* Config.option(Config.Redacted("GITHUB_TOKEN"))
      const org = yield* Config.String("GITHUB_ORG").pipe(Config.withDefault("golemcloud"))
      const app = yield* GitHubApp
      // The app's installation token once the app is installed; until then the GITHUB_TOKEN secret.
      const token = app.credentials.pipe(
        Effect.flatMap((credentials) =>
          credentials === null && Option.isSome(fallback)
            ? Effect.succeed(Redacted.value(fallback.value))
            : app.installationToken(org)
        ),
        Effect.mapError((e) => new GitHubError({ reason: e.reason }))
      )
      const authed = (yield* HttpClient.HttpClient).pipe(
        HttpClient.mapRequestEffect((request) =>
          Effect.map(token, (t) =>
            request.pipe(
              HttpClientRequest.prependUrl("https://api.github.com"),
              HttpClientRequest.bearerToken(t),
              HttpClientRequest.setHeader("user-agent", "golem-pr-dashboard")
            ))
        ),
        HttpClient.filterStatusOk
      )
      const client = authed.pipe(HttpClient.mapRequest(HttpClientRequest.acceptJson))

      const graphql = graphqlClient(client)

      const listOpen = Effect.fn("GitHub.listOpen")(function*(repo: string) {
        const out: Array<OpenPr> = []
        let after: string | null = null
        for (;;) {
          const data: typeof ListResponse.Type["data"] = yield* graphql(ListResponse, listQuery, {
            org,
            repo,
            after
          })
          if (data === null) return yield* new GitHubError({ reason: `${org}/${repo} not found` })
          out.push(...data.repository.pullRequests.nodes)
          const page: { readonly hasNextPage: boolean; readonly endCursor: string | null } =
            data.repository.pullRequests.pageInfo
          if (!page.hasNextPage) return out
          after = page.endCursor
        }
      })

      const details = Effect.fn("GitHub.details")(function*(repo: string, number: number) {
        const data: typeof DetailsResponse.Type["data"] = yield* graphql(
          DetailsResponse,
          detailsQuery,
          { org, repo, n: number }
        )
        if (data === null) {
          return yield* new GitHubError({ reason: `${org}/${repo}#${number} not found` })
        }
        return data.repository.pullRequest
      })

      const files = Effect.fn("GitHub.files")(function*(repo: string, number: number) {
        const out: Array<PrFile> = []
        for (let page = 1;; page++) {
          const batch = yield* client.get(`/repos/${org}/${repo}/pulls/${number}/files`, {
            urlParams: { per_page: 100, page }
          }).pipe(
            Effect.flatMap(HttpClientResponse.schemaBodyJson(FilesPage)),
            Effect.mapError((cause) => new GitHubError({ reason: cause.message }))
          )
          out.push(
            ...batch.map((f) => ({
              path: f.filename,
              additions: f.additions,
              deletions: f.deletions
            }))
          )
          // GitHub lists at most 3000 files of a pull request.
          if (batch.length < 100 || page >= 30) return out
        }
      })

      const { diff, openThreads } = enrichmentReads(authed, graphql, org)

      return GitHub.of({ listOpen, details, files, diff, openThreads })
    })
  ).pipe(Layer.provide(FetchHttpClient.layer))
}

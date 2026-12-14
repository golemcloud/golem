import { SqliteClient, SqliteMigrator } from "@effect/sql-sqlite-node"
import { Config, Context, Effect, Layer, Schema } from "effect"
import { SqlClient, type SqlError } from "effect/sql"
import { join } from "node:path"
import { Dashboard } from "../domain/Dashboard.ts"
import { LinearIssue, PrSource, Schedule } from "../domain/Inputs.ts"

export class StoreError
  extends Schema.TaggedError<StoreError, { readonly brand: unique symbol }>()("StoreError", {
    reason: Schema.String
  })
{}

// One stored pull request: the API responses it came from, and the GitHub values that tell the
// poller whether it changed.
export interface StoredPr {
  readonly key: string
  readonly updatedAt: string
  readonly headOid: string
  readonly source: PrSource
}

const PrJson = Schema.fromJsonString(PrSource)
const LinearJson = Schema.fromJsonString(Schema.Record(Schema.String, LinearIssue))
const ScheduleJson = Schema.fromJsonString(Schedule)
const DashboardJson = Schema.fromJsonString(Dashboard)

const Migrations = SqliteMigrator.layer({
  loader: SqliteMigrator.fromRecord({
    "0001_create_tables": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE pull_request (key TEXT PRIMARY KEY, updated_at TEXT NOT NULL, head_oid TEXT NOT NULL, source TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      // One row per source: "linear", "planning", and the computed "dashboard".
      yield* sql`CREATE TABLE snapshot (name TEXT PRIMARY KEY, body TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      yield* sql`CREATE TABLE sync (name TEXT PRIMARY KEY, at TEXT NOT NULL)`
    })
  })
})

const fail = (cause: SqlError.SqlError | Schema.SchemaError) =>
  new StoreError({ reason: cause.message })

export class Store extends Context.Service<Store, {
  readonly prs: Effect.Effect<ReadonlyArray<StoredPr>, StoreError>
  putPr(pr: StoredPr, at: string): Effect.Effect<void, StoreError>
  deletePrs(keys: ReadonlyArray<string>): Effect.Effect<void, StoreError>
  readonly linear: Effect.Effect<Record<string, LinearIssue> | null, StoreError>
  putLinear(issues: Record<string, LinearIssue>, at: string): Effect.Effect<void, StoreError>
  readonly schedule: Effect.Effect<Schedule | null, StoreError>
  putSchedule(schedule: Schedule, at: string): Effect.Effect<void, StoreError>
  readonly dashboard: Effect.Effect<Dashboard | null, StoreError>
  putDashboard(dashboard: Dashboard): Effect.Effect<void, StoreError>
  markSynced(name: string, at: string): Effect.Effect<void, StoreError>
  readonly synced: Effect.Effect<Record<string, string>, StoreError>
}>()("pr-dashboard/store/Store") {
  static readonly layer = Layer.effect(
    Store,
    Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient

      const readSnapshot = <A>(name: string, codec: Schema.Codec<A, string>) =>
        sql<{ body: string }>`SELECT body FROM snapshot WHERE name = ${name}`.pipe(
          Effect.flatMap((rows) =>
            rows[0] === undefined ? Effect.succeed(null) : Schema.decodeEffect(codec)(rows[0].body)
          ),
          Effect.mapError(fail)
        )
      const writeSnapshot = <A>(
        name: string,
        codec: Schema.Codec<A, string>,
        value: A,
        at: string
      ) =>
        Schema.encodeEffect(codec)(value).pipe(
          Effect.flatMap((
            body
          ) => sql`INSERT INTO snapshot (name, body, fetched_at) VALUES (${name}, ${body}, ${at})
              ON CONFLICT (name) DO UPDATE SET body = excluded.body, fetched_at = excluded.fetched_at`),
          Effect.asVoid,
          Effect.mapError(fail)
        )

      const prs = sql<
        { key: string; updated_at: string; head_oid: string; source: string }
      >`SELECT key, updated_at, head_oid, source FROM pull_request ORDER BY key`.pipe(
        Effect.flatMap((rows) =>
          Effect.forEach(rows, (row) =>
            Schema.decodeEffect(PrJson)(row.source).pipe(
              Effect.map((source): StoredPr => ({
                key: row.key,
                updatedAt: row.updated_at,
                headOid: row.head_oid,
                source
              }))
            ))
        ),
        Effect.mapError(fail)
      )
      const putPr = (pr: StoredPr, at: string) =>
        Schema.encodeEffect(PrJson)(pr.source).pipe(
          Effect.flatMap((
            source
          ) => sql`INSERT INTO pull_request (key, updated_at, head_oid, source, fetched_at) VALUES (${pr.key}, ${pr.updatedAt}, ${pr.headOid}, ${source}, ${at})
              ON CONFLICT (key) DO UPDATE SET updated_at = excluded.updated_at, head_oid = excluded.head_oid, source = excluded.source, fetched_at = excluded.fetched_at`),
          Effect.asVoid,
          Effect.mapError(fail)
        )
      const deletePrs = (keys: ReadonlyArray<string>) =>
        keys.length === 0
          ? Effect.void
          : sql`DELETE FROM pull_request WHERE ${sql.in("key", keys)}`.pipe(
            Effect.asVoid,
            Effect.mapError(fail)
          )

      const markSynced = (name: string, at: string) =>
        sql`INSERT INTO sync (name, at) VALUES (${name}, ${at}) ON CONFLICT (name) DO UPDATE SET at = excluded.at`
          .pipe(Effect.asVoid, Effect.mapError(fail))
      const synced = sql<{ name: string; at: string }>`SELECT name, at FROM sync`.pipe(
        Effect.map((rows) => Object.fromEntries(rows.map((r) => [r.name, r.at]))),
        Effect.mapError(fail)
      )

      return Store.of({
        prs,
        putPr,
        deletePrs,
        linear: readSnapshot("linear", LinearJson),
        putLinear: (issues, at) => writeSnapshot("linear", LinearJson, issues, at),
        schedule: readSnapshot("planning", ScheduleJson),
        putSchedule: (schedule, at) => writeSnapshot("planning", ScheduleJson, schedule, at),
        dashboard: readSnapshot("dashboard", DashboardJson),
        putDashboard: (dashboard) =>
          writeSnapshot("dashboard", DashboardJson, dashboard, dashboard.computedAt),
        markSynced,
        synced
      })
    })
  )

  // The database lives in the deployment's data directory, which survives redeploys.
  static readonly layerSqlite = Layer.unwrap(
    Effect.gen(function*() {
      const dir = yield* Config.String("AMP_DEPLOYMENT_DATA_DIRECTORY").pipe(
        Config.withDefault(".data")
      )
      return Store.layer.pipe(
        Layer.provide(Migrations),
        Layer.provideMerge(SqliteClient.layer({ filename: join(dir, "pr-dashboard.sqlite") }))
      )
    })
  )
}

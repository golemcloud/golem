import { SqliteClient, SqliteMigrator } from "@effect/sql-sqlite-node"
import { Config, Context, Effect, Layer, Schema } from "effect"
import { SqlClient, type SqlError } from "effect/sql"
import { join } from "node:path"
import { AppCredentials } from "../domain/AppCredentials.ts"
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
const AppCredentialsJson = Schema.fromJsonString(AppCredentials)

// A signed-in person. The session ID is the cookie value; checkedAt is the last org membership check.
export interface Session {
  readonly id: string
  readonly login: string
  readonly checkedAt: string
  readonly expiresAt: string
}

const Migrations = SqliteMigrator.layer({
  loader: SqliteMigrator.fromRecord({
    "0001_create_tables": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE pull_request (key TEXT PRIMARY KEY, updated_at TEXT NOT NULL, head_oid TEXT NOT NULL, source TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      // One row per source: "linear", "planning", the computed "dashboard" and the "github-app" credentials.
      yield* sql`CREATE TABLE snapshot (name TEXT PRIMARY KEY, body TEXT NOT NULL, fetched_at TEXT NOT NULL)`
      yield* sql`CREATE TABLE sync (name TEXT PRIMARY KEY, at TEXT NOT NULL)`
    }),
    "0002_create_sessions": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE session (id TEXT PRIMARY KEY, login TEXT NOT NULL, checked_at TEXT NOT NULL, expires_at TEXT NOT NULL)`
    }),
    // One row per Slack message sent, so a restart or refetch never sends the same message twice.
    "0003_create_notifications": Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient
      yield* sql`CREATE TABLE notification (pr_key TEXT NOT NULL, head_oid TEXT NOT NULL, sent_at TEXT NOT NULL, PRIMARY KEY (pr_key, head_oid))`
    })
  })
})

const fail = (cause: SqlError.SqlError | Schema.SchemaError) =>
  new StoreError({ reason: cause.message })

// Reads and writes of the snapshot table, one JSON document per name.
const snapshotQueries = (sql: SqlClient.SqlClient) => {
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
  return { readSnapshot, writeSnapshot }
}

// Reads and writes of the notification table.
const notificationQueries = (sql: SqlClient.SqlClient) => ({
  notified: sql<{ pr_key: string; head_oid: string }>`SELECT pr_key, head_oid FROM notification`
    .pipe(
      Effect.map((rows): ReadonlySet<string> =>
        new Set(rows.map((r) => `${r.pr_key}@${r.head_oid}`))
      ),
      Effect.mapError(fail)
    ),
  markNotified: (prKey: string, headOid: string, at: string) =>
    sql`INSERT INTO notification (pr_key, head_oid, sent_at) VALUES (${prKey}, ${headOid}, ${at}) ON CONFLICT DO NOTHING`
      .pipe(Effect.asVoid, Effect.mapError(fail))
})

// Reads and writes of the session table.
const sessionQueries = (sql: SqlClient.SqlClient) => {
  const session = (id: string) =>
    sql<
      { id: string; login: string; checked_at: string; expires_at: string }
    >`SELECT id, login, checked_at, expires_at FROM session WHERE id = ${id}`.pipe(
      Effect.map((rows) => {
        const row = rows[0]
        return row === undefined
          ? null
          : {
            id: row.id,
            login: row.login,
            checkedAt: row.checked_at,
            expiresAt: row.expires_at
          }
      }),
      Effect.mapError(fail)
    )
  const putSession = (s: Session) =>
    sql`INSERT INTO session (id, login, checked_at, expires_at) VALUES (${s.id}, ${s.login}, ${s.checkedAt}, ${s.expiresAt})
        ON CONFLICT (id) DO UPDATE SET checked_at = excluded.checked_at, expires_at = excluded.expires_at`
      .pipe(Effect.asVoid, Effect.mapError(fail))
  const deleteSession = (id: string) =>
    sql`DELETE FROM session WHERE id = ${id}`.pipe(Effect.asVoid, Effect.mapError(fail))
  return { session, putSession, deleteSession }
}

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
  readonly appCredentials: Effect.Effect<AppCredentials | null, StoreError>
  putAppCredentials(app: AppCredentials): Effect.Effect<void, StoreError>
  session(id: string): Effect.Effect<Session | null, StoreError>
  putSession(session: Session): Effect.Effect<void, StoreError>
  deleteSession(id: string): Effect.Effect<void, StoreError>
  // Keys of the sent notifications, as "<PR key>@<head commit>".
  readonly notified: Effect.Effect<ReadonlySet<string>, StoreError>
  markNotified(prKey: string, headOid: string, at: string): Effect.Effect<void, StoreError>
}>()("pr-dashboard/store/Store") {
  static readonly layer = Layer.effect(
    Store,
    Effect.gen(function*() {
      const sql = yield* SqlClient.SqlClient

      const { readSnapshot, writeSnapshot } = snapshotQueries(sql)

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

      const sessions = sessionQueries(sql)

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
        synced,
        appCredentials: readSnapshot("github-app", AppCredentialsJson),
        putAppCredentials: (app) =>
          writeSnapshot("github-app", AppCredentialsJson, app, new Date().toISOString()),
        ...sessions,
        ...notificationQueries(sql)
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

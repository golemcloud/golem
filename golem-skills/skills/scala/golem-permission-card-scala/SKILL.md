---
name: golem-permission-card-scala
description: "Managing permission cards in a Scala Golem actor (agent) with golem.host.PermissionsApi. Use when the user asks to derive, inspect, revoke or install permission cards, read the wallet, attach a scope card to an RPC call, or pass delegated authority across an actor or function (tool) boundary."
---

# Permission cards in Scala

`golem.host.PermissionsApi` is the typed API for `golem:permissions@0.1.0`. Three card types wrap
the opaque, unforgeable host resource:

- `PermissionCard`: a concrete card. Every grant names concrete owners and resources.
- `PolymorphicPermissionCard`: a template card. Its grants may contain slot variables (`?agent`,
  `?env`, ...), which the host resolves for each holder.
- `ScopeCard`: an invocation-local card for awaited RPC calls.

All three extend the sealed trait `Card`. The SDK offers no conversion between them. The host
checks every operation against the card verbs `card:derive`, `card:inspect`, `card:revoke` and
`card:install`.

```scala
import golem.host.PermissionsApi._
```

## Values

- `PatternGrant(className, owner, recipient, verb, resourceId)`: one grant pattern. `className` is
  the WIT `class` field.
- `CardView(lowerPositive, lowerNegative, upperPositive, upperNegative)`: the lattice of a card.
- `Bounds(lowerPositive, lowerNegative, upperPositive, upperNegative)`: a derivation request. Every
  list defaults to `Nil`.
- `Lifespan(duration: FiniteDuration)` or `Lifespan.iso8601("P30D")`: the duration must be
  positive. The host accepts only the `PnDTnHnMnS` form: days and time units, such as `"P2DT3H"`
  or `"PT90.5S"`.
- `Holder.Agent(agentId)` (a `golem.AgentId`, such as the one a client's `agentId()` returns), `Holder.Account(uuid)`,
  `Holder.App(uuid)`: the target of `install`. The host accepts only actor targets now and returns
  `PermissionError.NotPermitted` for account and app targets.
- `CardId`: opaque. It supports only equality and hashing, to compare `card.id` with
  `other.parents`. It has no constructor, accessor or codec, and it prints as `CardId(<opaque>)`.
- `PermissionError`: one case per WIT `permission-error` case, each with a `message`.
- `WalletCard`: one entry of `wallet()`, a sealed trait with the cases
  `WalletCard.Concrete(card: PermissionCard)`, `WalletCard.Template(card: PolymorphicPermissionCard)`
  and `WalletCard.Scope(card: ScopeCard)`. `entry.card` is the `Card` of any entry.

## Operations

```scala
// Module level
val entries: Future[List[WalletCard]]                = wallet()
val version: Future[WalletVersionToken]              = walletVersion()
val fromWallet: Future[Either[PermissionError, PersistentCard]] =
  deriveFromWallet(Bounds(lowerPositive = List(grant)), Some(Lifespan(1.hour)))
val scope: Future[Either[PermissionError, ScopeCard]] =
  deriveScope(List(parent), Bounds(lowerPositive = List(grant)))
val modules: List[KernelModule]                      = listModules()
val valid: Either[PermissionError, Unit]             = validateGrant(grant)

// Borrow any Card: it stays usable
card.id                                         // Future[CardId]
card.parents                                    // Future[List[CardId]]
card.expiresAt                                  // Future[Option[Timestamp]]
card.inspect()                                  // Future[Either[PermissionError, CardView]]

// PermissionCard and PolymorphicPermissionCard
card.derive(Bounds(...), Some(Lifespan(10.minutes)))  // Future[Either[PermissionError, PersistentCard]]
card.revoke()                                   // moves the card; Future[Either[PermissionError, Long]]: revoked card count
card.install(Holder.Agent(targetAgentId))     // moves the card; Future[Either[PermissionError, Unit]]

card.release()                                  // any Card: drop a handle that you do not keep
```

```scala
wallet().map(_.foreach {
  case WalletCard.Concrete(card) => card.release()
  case WalletCard.Template(card) => card.release()   // for example the actor's initial card
  case WalletCard.Scope(card)    => card.release()   // the scope card lent to this invocation
})
```

- Every operation except `release()`, `listModules()` and `validateGrant` is an asynchronous host
  call and returns a `Future`. While `id`, `parents`, `expiresAt`, `inspect()`, `derive` or
  `deriveScope` is pending it borrows its cards: `release()`, `revoke()`, `install` and sending the
  card throw `IllegalStateException` until the `Future` completes. Chain the next step on the
  `Future` instead of moving the card beside it. `revoke()` and `install` move the card when they
  are called, also when the host returns an error.

- For `card.derive`, the positive lists of `Bounds` are the grants of the parent to retain and the
  negative lists are the denials to add. For `deriveFromWallet` and `deriveScope`, the four lists
  are the complete requested lattice.
- Persistent derivation returns `PersistentCard.Concrete(card)` or `PersistentCard.Template(card)`,
  labelled by the host. Match the case before passing the card through a concrete or template schema.
  The sum supports the common card operations.
- Persistent derivation accepts owner slots such as `?agent` and `?env`.
  Slots in resource IDs are not supported and fail with `InvalidPattern`.
  Child slots name the eventual installed holder, not the deriving caller.
  A template parent is still resolved for the caller in
  whose wallet it is installed. Every possible child instantiation must narrow that resolved parent.
  The host stores the original slots; the universal envelope is proof only.
- Explicit derivation inherits the parent's exact denials and adds requested denials; wallet
  derivation takes complete bounds. Slot-bearing denials cannot prove universal attenuation, so
  the host may conservatively refuse a request; concrete inherited denials remain.
- Scope cards stay concrete: requested slots fail with `InvalidPattern` and an explicit message.
  For a slot-bearing function owner, the host does not resolve aliases against caller metadata and
  rejects metadata-dependent short flags. Use primary names.
- An expected failure is a `Left(PermissionError)`. A host trap is not converted: `id`, `parents`
  and `expiresAt` trap when the host does not know the handle, or when its card is revoked or
  expired.
- Revocation removes authority: a revoked card and the cards derived from it leave the holders'
  wallets. `inspect`, `derive`, `deriveScope` and `install` on a handle whose card is revoked or
  expired return `Left(PermissionError.CardRevoked)` or `Left(PermissionError.CardExpired)`, so
  `inspect` detects revocation.
- After a card is moved (revoked, installed, released or sent), every use throws
  `IllegalStateException`.
- `revoke` and `install` move the card before they call the host, also when the host returns an
  error, because the host drops the handle in both cases.
- `wallet()` returns owned handles, each labelled with its kind. Call `release()` on the cards that
  you do not keep. During an invocation that received a scope card, `wallet()` also lists it as a
  `WalletCard.Scope` if the actor holds `card:inspect`. Without `card:inspect` the scope card is
  sealed: it still authorizes the invocation but is not listed.

## Scope cards on RPC calls

A `ScopeCard` is an invocation-local card that the callee holds only while it runs the call.
Derive it with `deriveScope`, whose parents can be persistent cards and scope cards. Attach it to
an awaited call of a generated client; only a `ScopeCard` can be attached. Attaching borrows the
card; it stays usable after the call.

```scala
TargetClient.upsert("b").flatMap { target =>
  target.work.withScopeCard(scope)(input)           // one call
}

val scoped = TargetClient.upsert("b").map(_.withDefaultScopeCard(scope))
scoped.flatMap(_.work(input))                     // every awaited call carries the scope card
scoped.flatMap(_.work.trigger(input))             // never carries a scope card
val unscoped = scoped.map(_.withoutDefaultScopeCard)
```

`ScopeCard` has no `revoke`, `install` or `derive` and no codec, so it cannot be sent as an
argument or result. Its `expiresAt` is the earliest expiry of its root cards, or `None` when no root
card expires; the scope card stops authorizing then. A callee that lists its lent scope card sees
the same expiry. A scope card is valid only during the invocation that derived it or that it was
lent to. Keeping it is safe and
`release()` on it is always safe, but in a later invocation attaching it (also as a client default)
makes awaited calls fail with `denied`, and using it as a `deriveScope` parent returns
`PermissionError.NotPermitted`. Derive a new scope card in each invocation. An
awaited call whose scope card was released fails with `IllegalStateException` before any argument
is sent: argument cards, quota tokens and secrets stay with the caller (a card released meanwhile is
dropped), and stream arguments are closed. The reflection clients report this case as
`Left(GolemReflectError.Validation(...))`.

Only the awaited call (`apply`) carries a scope card. `trigger` and `scheduleAt`, which return an
`Invocation` handle, never carry one. The reflection clients take an optional `scopeCard` on
their awaited `invoke`, `invokeJson` and `invokeValue`. Bridge clients that `golem` generates for
Scala guests offer the same `withScopeCard` and `withDefaultScopeCard` members. They map a
`permission-card { polymorphic: true }` parameter or result to `PolymorphicPermissionCard` and a
`permission-card { polymorphic: false }` one to `PermissionCard`. Function clients have no scope-card
option.
The clients that the sbt and Mill plugins generate use the names `withDefaultScopeCard`,
`withoutDefaultScopeCard` and `GolemScopeCardCall`: code generation fails for an actor method with
one of the first two names, or for a signature that uses a bare type named `GolemScopeCardCall`
(refer to such a type by its qualified name). The `golem` bridge clients rename a colliding actor
method instead, for example to `withDefaultScopeCard_2`.

## Sending a card

`PermissionCard` and `PolymorphicPermissionCard` have schema codecs, so each can be a parameter or
result of an actor method or a function command. The schema of a `PermissionCard` is
`permission-card { polymorphic: false }`, and the schema of a `PolymorphicPermissionCard` is
`permission-card { polymorphic: true }`:

```scala
trait Receiver extends BaseAgent {
  def accept(card: golem.host.PermissionsApi.PermissionCard): Future[Boolean]
  def acceptTemplate(card: golem.host.PermissionsApi.PolymorphicPermissionCard): Future[Boolean]
}
```

Generated RPC clients copy method signatures but not the imports of the actor trait's file, so
write the fully qualified card type names in an actor trait.

A received card is decoded into the type that the parameter or result declares, and so is any card
that goes through a schema codec. The host refuses an actor call input or output whose card does
not match the declared kind, and it keeps the real kind of the card, so the declared type gives no authority.

The rules below apply to `PermissionCard` and `PolymorphicPermissionCard` in the same way. Sending
a card moves it: the sender can no longer use it. To keep authority and also send it,
derive a child card and send the child. A card has no data codec: it cannot be serialized,
persisted or rebuilt from a `CardId`, a UUID or a string. A raw host resource wraps into at most one
card object while that card holds it, and a decoded schema holder into at most one card object
ever: decoding rejects a resource or holder that another card owns, also from a hand-built JS value
tree, and leaves that card untouched. A JS value that is not a host resource decodes into a card whose every
use the host rejects. The host checks the authority of every handle, so the worst case is a second
wrapper around a resource that your code imported through its own raw JS bindings, never new
authority.

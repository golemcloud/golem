// define a grant for connections to the orders API only:
val ordersApi = PermissionsApi.PatternGrant(
  className = "network", owner = "", recipient = "*",
  verb = "connect", resourceId = "orders.example.com:443", //@
)

def shareOrders(target: AgentId) =
  val bounds =
    PermissionsApi.Bounds(lowerPositive = List(ordersApi))
  for
    parent <- PermissionsApi.deriveFromWallet(bounds).map(_.orThrow)
    // install a one-hour child; keep its parent for revocation:
    child <- parent.derive(
      bounds, Some(PermissionsApi.Lifespan.iso8601("PT1H")), //@
    ).map(_.orThrow)
    holder = PermissionsApi.Holder.Agent(target)
    _ <- child.install(holder).map(_.orThrow) //@
  yield parent

def revokeOrders(parent: PermissionsApi.PersistentCard) =
  // revoking it revokes the child and every card derived from it:
  parent.revoke().map(_.orThrow) //@

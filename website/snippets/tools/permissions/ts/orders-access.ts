// define a grant for connections to the orders API only:
const ordersApi: permissions.PatternGrant = {
  class: 'network', owner: '', recipient: '*',
  verb: 'connect', resourceId: 'orders.example.com:443', //@
}

export async function shareOrders(target: AgentId) {
  const bounds = { lowerPositive: [ordersApi] }
  const parent = (await permissions.deriveFromWallet(bounds))
    .unwrap()
  // install a one-hour child; keep its parent for revocation:
  const child = (await parent.derive(
    bounds, permissions.Lifespan.iso8601('PT1H'), //@
  )).unwrap()
  const holder = permissions.Holder.agent(target)
  const installed = await child.install(holder) //@
  installed.unwrap()
  return parent
}

export async function revokeOrders(parent: Card) {
  // revoking it revokes the child and every card derived from it:
  const revoked = await parent.revoke() //@
  revoked.unwrap()
}

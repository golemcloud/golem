package golem

import scala.scalajs.js

/** Fixture-only metadata override; every invocation still uses the SDK dispatcher. */
object CancellationProbeMetadata {
  def main(): Unit = {
    val exports = runtime.__generated.autoregister.toolstreaming.RegisterAgents
    val guest = exports.golemAgent200Guest
    require(guest eq exports.guest, "guest export aliases differ")
    val discover = guest.discoverAgentTypes.asInstanceOf[js.Function0[js.Array[js.Dynamic]]]
    val definition = guest.getDefinition.asInstanceOf[js.Function0[js.Dynamic]]
    def nonserial(metadata: js.Dynamic): js.Dynamic =
      if (metadata.typeName.asInstanceOf[String] == "ScalaCancellationProbe")
        js.Object.assign(js.Dynamic.literal(), metadata.asInstanceOf[js.Object], js.Dynamic.literal(serial = false))
          .asInstanceOf[js.Dynamic]
      else metadata
    guest.discoverAgentTypes = (() => discover().map(nonserial)): js.Function0[js.Array[js.Dynamic]]
    guest.getDefinition = (() => nonserial(definition())): js.Function0[js.Dynamic]
  }
}

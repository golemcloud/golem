package agentsdk

import golem.BaseAgent
import golem.config.{AgentConfig, Config, MacAlgorithm, MacSignature, Secret}
import golem.runtime.annotations.{agentDefinition, agentImplementation}
import zio.blocks.schema.Schema

import java.nio.charset.StandardCharsets.UTF_8
import scala.concurrent.Future

final case class MacVerifierConfig(secret: Secret[String])
object MacVerifierConfig {
  implicit val schema: Schema[MacVerifierConfig] = Schema.derived
}

@agentDefinition()
trait MacVerifierAgent extends BaseAgent with AgentConfig[MacVerifierConfig] {
  class Id(val name: String)

  /** Checks the hexadecimal HMAC-SHA256 signature of `message` with the configured key. */
  def verify(message: String, signature: String): Future[Boolean]
}

@agentImplementation()
final class MacVerifierAgentImpl(name: String, config: Config[MacVerifierConfig]) extends MacVerifierAgent {
  override def verify(message: String, signature: String): Future[Boolean] =
    config.value.secret.verifyMac(MacAlgorithm.HmacSha256, message.getBytes(UTF_8), MacSignature.Hex(signature))
}

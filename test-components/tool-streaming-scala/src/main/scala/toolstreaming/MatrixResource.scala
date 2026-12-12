package toolstreaming

import golem.config.{AgentConfig, Config, Secret}
import golem.host.QuotaApi.{NamedQuotaToken, QuotaToken}
import golem.host.SecretApi
import golem.runtime.annotations.*
import golem.schema.{AgentStream, GuestPermissionCardHandle, GuestSecretHandle}
import golem.{BaseAgent, HostApi, InvocationContext, UInt}
import zio.blocks.schema.Schema

import scala.concurrent.ExecutionContext
import scala.concurrent.Future

final case class SecretExchange(
  provider: String,
  principal: String,
  ownerAgentId: String,
  revealed: Boolean,
  secret: GuestSecretHandle
)

final case class QuotaExchange(
  provider: String,
  principal: String,
  ownerAgentId: String,
  reserved: Boolean,
  token: NamedQuotaToken["matrix-capacity"]
)

final case class PermissionExchange(
  provider: String,
  principal: String,
  ownerAgentId: String,
  card: GuestPermissionCardHandle
)

final case class PermissionIssue(
  card: GuestPermissionCardHandle,
  issuer: String,
  principal: String,
  ownerAgentId: String
)

@toolDefinition(name = "matrix-resource", version = "1.0.0")
trait MatrixResourceTool {
  def secret(): MatrixSecretTool
  def quota(): MatrixQuotaTool
  def permissions(): MatrixPermissionsTool
  def typed(): MatrixTypedTool
}

@toolDefinition(name = "secret", version = "1.0.0")
trait MatrixSecretTool {
  @command(name = "exchange")
  def secretExchange(secret: GuestSecretHandle, context: InvocationContext): Future[SecretExchange]
}

@toolDefinition(name = "quota", version = "1.0.0")
trait MatrixQuotaTool {
  @command(name = "exchange")
  def quotaExchange(token: NamedQuotaToken["matrix-capacity"], context: InvocationContext): Future[QuotaExchange]
}

@toolDefinition(name = "permissions", version = "1.0.0")
trait MatrixPermissionsTool {
  @command(name = "exchange")
  def permissionExchange(card: GuestPermissionCardHandle, context: InvocationContext): Future[PermissionExchange]
}

@toolDefinition(name = "typed", version = "1.0.0")
trait MatrixTypedTool {
  def transform(input: AgentStream[UInt]): AgentStream[UInt]
}

@toolDefinition(name = "matrix-permission-issuer", version = "1.0.0")
trait MatrixPermissionIssuer {
  def issue(context: InvocationContext): PermissionIssue
}

@toolImplementation()
final class MatrixResourceToolImpl extends MatrixResourceTool {
  override def secret(): MatrixSecretTool           = new MatrixSecretToolImpl
  override def quota(): MatrixQuotaTool             = new MatrixQuotaToolImpl
  override def permissions(): MatrixPermissionsTool = new MatrixPermissionsToolImpl
  override def typed(): MatrixTypedTool             = new MatrixTypedToolImpl
}

final class MatrixSecretToolImpl extends MatrixSecretTool {
  private implicit val ec: ExecutionContext = golem.concurrent.Implicits.global

  override def secretExchange(secret: GuestSecretHandle, context: InvocationContext): Future[SecretExchange] = {
    matrixResourceEvidence(context).flatMap { case (provider, principalEvidence, ownerAgentId) =>
      SecretApi.reveal[String](secret).map { value =>
        SecretExchange(
          provider = provider,
          principal = principalEvidence,
          ownerAgentId = ownerAgentId,
          revealed = value == "matrix-secret-value",
          secret = secret
        )
      }
    }
  }
}

final class MatrixQuotaToolImpl extends MatrixQuotaTool {
  private implicit val ec: ExecutionContext = golem.concurrent.Implicits.global

  override def quotaExchange(
    token: NamedQuotaToken["matrix-capacity"],
    context: InvocationContext
  ): Future[QuotaExchange] = {
    matrixResourceEvidence(context).flatMap { case (provider, principalEvidence, ownerAgentId) =>
      token.reserve(BigInt(1)).flatMap {
        case Right(reservation) => reservation.commit(BigInt(1)).map(_ => true)
        case Left(_)            => Future.successful(false)
      }.map { reserved =>
        QuotaExchange(provider, principalEvidence, ownerAgentId, reserved, token)
      }
    }
  }
}

final class MatrixPermissionsToolImpl extends MatrixPermissionsTool {
  private implicit val ec: ExecutionContext = golem.concurrent.Implicits.global

  override def permissionExchange(
    card: GuestPermissionCardHandle,
    context: InvocationContext
  ): Future[PermissionExchange] =
    matrixResourceEvidence(context).map { case (provider, principalEvidence, ownerAgentId) =>
      PermissionExchange(provider, principalEvidence, ownerAgentId, card)
    }
}

final class MatrixTypedToolImpl extends MatrixTypedTool {
  private implicit val ec: ExecutionContext = ExecutionContext.parasitic

  override def transform(input: AgentStream[UInt]): AgentStream[UInt] =
    input.map(value => UInt(value.value * 3L + 1L))
}

private def matrixResourceEvidence(context: InvocationContext)(implicit
  ec: ExecutionContext
): Future[(String, String, String)] =
  HostApi.getSelfMetadata().map { self =>
    (
      "scala",
      s"${context.caller.original.toString}|${context.caller.immediate.toString}",
      self.agentId.toString
    )
  }

/**
 * The evidence of a caller whose original caller is the user with the
 * acceptance subject.
 */
private def isAcceptanceCaller(text: String): Boolean = {
  val original = text.takeWhile(_ != '|')
  original.startsWith("user (") && original.endsWith(",\"matrix-resource-acceptance\")")
}

final case class MatrixResourceConfig(secret: Secret[String])
object MatrixResourceConfig {
  implicit val schema: Schema[MatrixResourceConfig] = Schema.derived
}

final case class MatrixResourceObservation(
  secretFirstProvider: String,
  secretSecondProvider: String,
  secretFirstRevealed: Boolean,
  secretSecondRevealed: Boolean,
  secretPrincipal: String,
  secretOwnerAgentId: String,
  quotaProvider: String,
  quotaReserved: Boolean,
  quotaReturnedUsable: Boolean,
  quotaOriginalConsumed: Boolean,
  quotaPrincipal: String,
  quotaOwnerAgentId: String,
  permissionSupported: Boolean,
  permissionProvider: String,
  permissionSameIdentity: Boolean,
  permissionOriginalConsumed: Boolean,
  permissionPrincipal: String,
  permissionOwnerAgentId: String,
  typedValues: List[UInt]
)
object MatrixResourceObservation {
  implicit val schema: Schema[MatrixResourceObservation] = Schema.derived
}

@agentDefinition()
trait ScalaResourceToolStreamingCaller extends BaseAgent with AgentConfig[MatrixResourceConfig] {
  class Id(val name: String)
  def matrix_secret_observation(): Future[MatrixResourceObservation]
  def matrix_quota_observation(): Future[MatrixResourceObservation]
  def matrix_permission_observation(): Future[MatrixResourceObservation]
  def matrix_typed_stream_observation(): Future[MatrixResourceObservation]
  def matrix_resource_observation(): Future[MatrixResourceObservation]
}

@agentImplementation()
final class ScalaResourceToolStreamingCallerImpl(name: String, config: Config[MatrixResourceConfig])
    extends ScalaResourceToolStreamingCaller {
  private implicit val ec: ExecutionContext = ExecutionContext.global

  private def emptyObservation: MatrixResourceObservation =
    MatrixResourceObservation(
      secretFirstProvider = "",
      secretSecondProvider = "",
      secretFirstRevealed = false,
      secretSecondRevealed = false,
      secretPrincipal = "",
      secretOwnerAgentId = "",
      quotaProvider = "",
      quotaReserved = false,
      quotaReturnedUsable = false,
      quotaOriginalConsumed = false,
      quotaPrincipal = "",
      quotaOwnerAgentId = "",
      permissionSupported = false,
      permissionProvider = "",
      permissionSameIdentity = false,
      permissionOriginalConsumed = false,
      permissionPrincipal = "",
      permissionOwnerAgentId = "",
      typedValues = Nil
    )

  override def matrix_secret_observation(): Future[MatrixResourceObservation] = {
    val configuredSecret = config.value.secret.handle()
    MatrixResourceToolClient().secret().secretExchange(configuredSecret).flatMap {
      case Left(error)  => Future.failed(new IllegalStateException(s"first matrix secret exchange failed: $error"))
      case Right(first) =>
        MatrixResourceToolClient().secret().secretExchange(first.secret).map {
          case Left(error)   => throw new IllegalStateException(s"second matrix secret exchange failed: $error")
          case Right(second) =>
            emptyObservation.copy(
              secretFirstProvider = first.provider,
              secretSecondProvider = second.provider,
              secretFirstRevealed = first.revealed,
              secretSecondRevealed = second.revealed,
              secretPrincipal = second.principal,
              secretOwnerAgentId = second.ownerAgentId
            )
        }
    }
  }

  override def matrix_quota_observation(): Future[MatrixResourceObservation] = {
    val original = QuotaToken.named["matrix-capacity"](BigInt(2))
    MatrixResourceToolClient().quota().quotaExchange(original).flatMap {
      case Left(error)     => Future.failed(new IllegalStateException(s"matrix quota exchange failed: $error"))
      case Right(exchange) =>
        val originalConsumed = !original.isPresent
        exchange.token.reserve(BigInt(0)).flatMap {
          case Right(reservation) => reservation.commit(BigInt(0)).map(_ => true)
          case Left(_)            => Future.successful(false)
        }.map { returnedUsable =>
          emptyObservation.copy(
            quotaProvider = exchange.provider,
            quotaReserved = exchange.reserved,
            quotaReturnedUsable = returnedUsable,
            quotaOriginalConsumed = originalConsumed,
            quotaPrincipal = exchange.principal,
            quotaOwnerAgentId = exchange.ownerAgentId
          )
        }
    }
  }

  override def matrix_permission_observation(): Future[MatrixResourceObservation] =
    MatrixPermissionIssuerClient().issue().flatMap {
      case Left(error)                            => Future.failed(new IllegalStateException(s"matrix permission issue failed: $error"))
      case Right(issue) if issue.issuer != "rust" =>
        Future.failed(new IllegalStateException(s"matrix permission issuer was ${issue.issuer}, expected rust"))
      case Right(issue) if !isAcceptanceCaller(issue.principal) =>
        Future.failed(
          new IllegalStateException(
            s"matrix permission issuer principal was ${issue.principal}, expected a user caller with subject matrix-resource-acceptance"
          )
        )
      case Right(issue) =>
        requireCallingOwner(issue.ownerAgentId).flatMap { _ =>
        val original = issue.card
        MatrixResourceToolClient().permissions().permissionExchange(original).map {
          case Left(error)     => throw new IllegalStateException(s"matrix permission exchange failed: $error")
          case Right(exchange) =>
            val originalConsumed = !original.isPresent
            emptyObservation.copy(
              permissionSupported = true,
              permissionProvider = exchange.provider,
              permissionSameIdentity = originalConsumed && exchange.card.isPresent,
              permissionOriginalConsumed = originalConsumed,
              permissionPrincipal = exchange.principal,
              permissionOwnerAgentId = exchange.ownerAgentId
            )
        }
        }
    }

  override def matrix_typed_stream_observation(): Future[MatrixResourceObservation] =
    typedValues().map(values => emptyObservation.copy(typedValues = values))

  override def matrix_resource_observation(): Future[MatrixResourceObservation] = {
    val configuredSecret = config.value.secret.handle()

    MatrixResourceToolClient().secret().secretExchange(configuredSecret).flatMap {
      case Left(error)        => Future.failed(new IllegalStateException(s"first matrix secret exchange failed: $error"))
      case Right(firstSecret) =>
        MatrixResourceToolClient().secret().secretExchange(firstSecret.secret).flatMap {
          case Left(error)         => Future.failed(new IllegalStateException(s"second matrix secret exchange failed: $error"))
          case Right(secondSecret) =>
            val quota = QuotaToken.named["matrix-capacity"](BigInt(2))
            MatrixResourceToolClient().quota().quotaExchange(quota).flatMap {
              case Left(error)          => Future.failed(new IllegalStateException(s"matrix quota exchange failed: $error"))
              case Right(quotaExchange) =>
                val quotaOriginalConsumed = !quota.isPresent
                quotaExchange.token
                  .reserve(BigInt(0))
                  .flatMap {
                    case Right(reservation) => reservation.commit(BigInt(0)).map(_ => true)
                    case Left(_)            => Future.successful(false)
                  }
                  .flatMap { quotaReturnedUsable =>
                    MatrixPermissionIssuerClient().issue().flatMap {
                      case Left(error) =>
                        Future.failed(new IllegalStateException(s"matrix permission issue failed: $error"))
                      case Right(issue) if issue.issuer != "rust" =>
                        Future.failed(
                          new IllegalStateException(s"matrix permission issuer was ${issue.issuer}, expected rust")
                        )
                      case Right(issue) if !isAcceptanceCaller(issue.principal) =>
                        Future.failed(
                          new IllegalStateException(
                            s"matrix permission issuer principal was ${issue.principal}, expected a user caller with subject matrix-resource-acceptance"
                          )
                        )
                      case Right(issue) =>
                        requireCallingOwner(issue.ownerAgentId).flatMap { _ =>
                        val originalCard = issue.card
                        MatrixResourceToolClient().permissions().permissionExchange(originalCard).flatMap {
                          case Left(error) =>
                            Future.failed(new IllegalStateException(s"matrix permission exchange failed: $error"))
                          case Right(permissionExchange) =>
                            val permissionOriginalConsumed = !originalCard.isPresent
                            val permissionSameIdentity     =
                              permissionOriginalConsumed && permissionExchange.card.isPresent
                            typedValues().map { values =>
                              MatrixResourceObservation(
                                secretFirstProvider = firstSecret.provider,
                                secretSecondProvider = secondSecret.provider,
                                secretFirstRevealed = firstSecret.revealed,
                                secretSecondRevealed = secondSecret.revealed,
                                secretPrincipal = secondSecret.principal,
                                secretOwnerAgentId = secondSecret.ownerAgentId,
                                quotaProvider = quotaExchange.provider,
                                quotaReserved = quotaExchange.reserved,
                                quotaReturnedUsable = quotaReturnedUsable,
                                quotaOriginalConsumed = quotaOriginalConsumed,
                                quotaPrincipal = quotaExchange.principal,
                                quotaOwnerAgentId = quotaExchange.ownerAgentId,
                                permissionSupported = true,
                                permissionProvider = permissionExchange.provider,
                                permissionSameIdentity = permissionSameIdentity,
                                permissionOriginalConsumed = permissionOriginalConsumed,
                                permissionPrincipal = permissionExchange.principal,
                                permissionOwnerAgentId = permissionExchange.ownerAgentId,
                                typedValues = values
                              )
                            }
                        }
                        }
                    }
                  }
            }
        }
    }
  }

  /** Fails unless the issuer reports this agent as the owner of its card. */
  private def requireCallingOwner(ownerAgentId: String): Future[Unit] =
    HostApi.getSelfMetadata().flatMap { self =>
      if (ownerAgentId != self.agentId.toString)
        Future.failed(
          new IllegalStateException(s"matrix permission issuer owner was $ownerAgentId, expected the calling agent")
        )
      else Future.unit
    }

  private def typedValues(): Future[List[UInt]] = {
    val values = Iterator(UInt(2), UInt(5), UInt(9))
    val input  = AgentStream.fromPull(() => Future.successful(if (values.hasNext) Some(values.next()) else None))
    MatrixResourceToolClient().typed().transform(input).flatMap {
      case Left(error)   => Future.failed(new IllegalStateException(s"matrix-resource typed transform failed: $error"))
      case Right(output) => drainAgentStream(output, Nil)
    }
  }

  private def drainAgentStream(stream: AgentStream[UInt], values: List[UInt]): Future[List[UInt]] =
    stream.pull().flatMap {
      case Some(value) => drainAgentStream(stream, values :+ value)
      case None        => Future.successful(values)
    }
}

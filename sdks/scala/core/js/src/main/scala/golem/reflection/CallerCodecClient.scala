/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.reflection

import golem.config.{ConfigOverride, ConfigOverrideEncoder}
import golem.runtime.{InputRecordCodec, OutputCodec, OutputMetadata}
import golem.schema.SchemaValue
import golem.Datetime

import java.util.UUID
import scala.concurrent.Future
import scala.scalajs.concurrent.JSExecutionContext.Implicits.queue
import scala.annotation.targetName
import scala.util.control.NonFatal

sealed trait AgentClientCapability
sealed trait MethodOnly    extends AgentClientCapability
sealed trait Full          extends AgentClientCapability
sealed trait DurableFull   extends Full
sealed trait EphemeralFull extends Full
sealed trait NoConfig

sealed trait CanBindAgentClient[Capability <: AgentClientCapability]

object CanBindAgentClient {
  implicit object MethodOnlyCanBind  extends CanBindAgentClient[MethodOnly]
  implicit object DurableFullCanBind extends CanBindAgentClient[DurableFull]
}

trait AgentConfigCodec[Config] {
  def overrides(config: Config): List[ConfigOverride]
}

object AgentConfigCodec {
  def apply[Config](encode: Config => List[ConfigOverride]): AgentConfigCodec[Config] =
    new AgentConfigCodec[Config] {
      def overrides(config: Config): List[ConfigOverride] = encode(config)
    }
}

/** A discovery-free, caller-owned static agent client definition. */
final class AgentClientDefinition[Capability <: AgentClientCapability, Constructor, Config] private (
  private[reflection] val contractName: Option[String],
  private[reflection] val contractMode: Option[AgentMode],
  private[reflection] val constructorCodec: Option[InputRecordCodec[Constructor]],
  private[reflection] val configCodec: Option[AgentConfigCodec[Config]]
) {
  def method[Input, Output](
    name: String,
    input: InputRecordCodec[Input],
    output: OutputCodec[Output]
  ): CallerCodecMethod[Input, Output] =
    CallerCodecMethod(name, input, output)

  def client(implicit full: Capability <:< Full): CallerCodecClientFactory[Constructor, Config] =
    new CallerCodecClientFactory(this.asInstanceOf[AgentClientDefinition[Full, Constructor, Config]])

  def actorId(
    input: Constructor,
    phantomId: Option[UUID] = None
  )(implicit full: Capability <:< Full): Either[GolemReflectError, ParsedAgentId] = agentId(input, phantomId)

  def agentId(
    input: Constructor,
    phantomId: Option[UUID] = None
  )(implicit full: Capability <:< Full): Either[GolemReflectError, ParsedAgentId] =
    try ParsedAgentId.create(contractName.get, constructorCodec.get.toValue(input), phantomId)
    catch { case NonFatal(error) => Left(GolemReflectError.SchemaEncode(error.getMessage)) }

  def bind(agentId: ParsedAgentId)(implicit
    canBind: CanBindAgentClient[Capability]
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    bindWithOverrides(agentId, Nil)

  /**
   * Overrides are used only if binding creates a worker; an existing worker
   * keeps its initial config.
   */
  def bindWithOverrides(agentId: ParsedAgentId, overrides: List[ConfigOverride])(implicit
    canBind: CanBindAgentClient[Capability]
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    for {
      parts <- agentId.parts
      _     <- contractName match {
             case None       => Right(())
             case Some(name) =>
               Either.cond(
                 parts.typeName == name,
                 (),
                 GolemReflectError.Identity(s"Agent client definition '$name' cannot bind '${parts.typeName}'")
               )
           }
      _ <- contractMode match {
             case Some(AgentMode.Ephemeral) =>
               Left(
                 GolemReflectError.Identity(
                   s"Cannot bind an existing identity to ephemeral agent type '${contractName.get}'"
                 )
               )
             case _ => Right(())
           }
      _ <- constructorCodec match {
             case None        => Right(())
             case Some(codec) => ReflectionInternals.validate(SchemaRef(codec.graph), parts.constructorValue)
           }
      transport <- Transport.create(parts.typeName, parts.constructorValue, parts.phantomId, overrides)
    } yield new CallerCodecAgentClient(transport)

  def bindWithConfig(agentId: ParsedAgentId, config: Config)(implicit
    full: Capability <:< Full,
    canBind: CanBindAgentClient[Capability]
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    try bindWithOverrides(agentId, configCodec.fold(List.empty[ConfigOverride])(_.overrides(config)))
    catch { case NonFatal(error) => Left(GolemReflectError.SchemaEncode(error.getMessage)) }
}

object AgentClientDefinition {
  def methodOnly: AgentClientDefinition[MethodOnly, Unit, NoConfig] =
    new AgentClientDefinition(None, None, None, None)

  def full[Constructor](
    name: String,
    constructor: InputRecordCodec[Constructor]
  ): AgentClientDefinition[DurableFull, Constructor, NoConfig] =
    new AgentClientDefinition(Some(name), Some(AgentMode.Durable), Some(constructor), None)

  @targetName("completeDurable")
  def full[Constructor](
    name: String,
    mode: AgentMode.Durable.type,
    constructor: InputRecordCodec[Constructor]
  ): AgentClientDefinition[DurableFull, Constructor, NoConfig] =
    new AgentClientDefinition(Some(name), Some(mode), Some(constructor), None)

  @targetName("completeEphemeral")
  def full[Constructor](
    name: String,
    mode: AgentMode.Ephemeral.type,
    constructor: InputRecordCodec[Constructor]
  ): AgentClientDefinition[EphemeralFull, Constructor, NoConfig] =
    new AgentClientDefinition(Some(name), Some(mode), Some(constructor), None)

  @targetName("completeDurableWithConfig")
  def full[Constructor, Config](
    name: String,
    mode: AgentMode.Durable.type,
    constructor: InputRecordCodec[Constructor],
    config: AgentConfigCodec[Config]
  ): AgentClientDefinition[DurableFull, Constructor, Config] =
    new AgentClientDefinition(Some(name), Some(mode), Some(constructor), Some(config))

  @targetName("completeEphemeralWithConfig")
  def full[Constructor, Config](
    name: String,
    mode: AgentMode.Ephemeral.type,
    constructor: InputRecordCodec[Constructor],
    config: AgentConfigCodec[Config]
  ): AgentClientDefinition[EphemeralFull, Constructor, Config] =
    new AgentClientDefinition(Some(name), Some(mode), Some(constructor), Some(config))
}

final case class CallerCodecMethod[Input, Output](
  name: String,
  input: InputRecordCodec[Input],
  output: OutputCodec[Output]
)

final case class CallerCodecPhantomClient(
  agentId: ParsedAgentId,
  phantomId: UUID,
  client: CallerCodecAgentClient
) {
  def actorId: ParsedAgentId = agentId
}

final class CallerCodecClientFactory[Constructor, Config] private[reflection] (
  definition: AgentClientDefinition[Full, Constructor, Config]
) {
  def get(input: Constructor): Either[GolemReflectError, CallerCodecAgentClient] =
    getWithOverrides(input, Nil)

  def get(input: Constructor, config: Config): Either[GolemReflectError, CallerCodecAgentClient] =
    encodeConfig(config).flatMap(getWithOverrides(input, _))

  def getPhantom(input: Constructor, phantomId: UUID): Either[GolemReflectError, CallerCodecAgentClient] =
    create(input, Some(phantomId), Nil)

  def getPhantom(
    input: Constructor,
    phantomId: UUID,
    config: Config
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    encodeConfig(config).flatMap(create(input, Some(phantomId), _))

  def newPhantom(
    input: Constructor
  ): Either[GolemReflectError, Either[CallerCodecAgentClient, CallerCodecPhantomClient]] =
    newPhantomWithOverrides(input, Nil)

  def newPhantom(
    input: Constructor,
    config: Config
  ): Either[GolemReflectError, Either[CallerCodecAgentClient, CallerCodecPhantomClient]] =
    encodeConfig(config).flatMap(newPhantomWithOverrides(input, _))

  private def newPhantomWithOverrides(
    input: Constructor,
    overrides: List[ConfigOverride]
  ): Either[GolemReflectError, Either[CallerCodecAgentClient, CallerCodecPhantomClient]] =
    if (definition.contractMode.contains(AgentMode.Ephemeral)) create(input, None, overrides).map(Left(_))
    else {
      val phantom = UUID.randomUUID()
      for {
        constructor <- encodeConstructor(input)
        id          <- ParsedAgentId.create(definition.contractName.get, constructor, Some(phantom))
        transport   <- Transport.create(definition.contractName.get, constructor, Some(phantom), overrides)
        client       = new CallerCodecAgentClient(transport)
      } yield Right(CallerCodecPhantomClient(id, phantom, client))
    }

  private def getWithOverrides(input: Constructor, overrides: List[ConfigOverride]) =
    requireDurable("get").flatMap(_ => create(input, None, overrides))

  private def create(
    input: Constructor,
    phantomId: Option[UUID],
    overrides: List[ConfigOverride]
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    encodeConstructor(input).flatMap(createValue(_, phantomId, overrides))

  private def createValue(
    constructor: SchemaValue,
    phantomId: Option[UUID],
    overrides: List[ConfigOverride]
  ): Either[GolemReflectError, CallerCodecAgentClient] =
    Transport
      .create(definition.contractName.get, constructor, phantomId, overrides)
      .map(new CallerCodecAgentClient(_))

  private def encodeConstructor(input: Constructor): Either[GolemReflectError, SchemaValue] =
    try Right(definition.constructorCodec.get.toValue(input))
    catch { case NonFatal(error) => Left(GolemReflectError.SchemaEncode(error.getMessage)) }

  private def requireDurable(operation: String): Either[GolemReflectError, Unit] =
    Either.cond(
      definition.contractMode.contains(AgentMode.Durable),
      (),
      GolemReflectError.Identity(s"$operation is not available for ephemeral agent types")
    )

  private def encodeConfig(config: Config): Either[GolemReflectError, List[ConfigOverride]] =
    try Right(definition.configCodec.fold(List.empty[ConfigOverride])(_.overrides(config)))
    catch { case NonFatal(error) => Left(GolemReflectError.SchemaEncode(error.getMessage)) }
}

final class CallerCodecAgentClient private[reflection] (transport: Transport) {
  def method[Input, Output](definition: CallerCodecMethod[Input, Output]): CallerCodecBoundMethod[Input, Output] =
    new CallerCodecBoundMethod(definition, transport)
}

final class CallerCodecBoundMethod[Input, Output] private[reflection] (
  definition: CallerCodecMethod[Input, Output],
  transport: Transport
) {

  /**
   * `scopeCard` is borrowed by the awaited call; see
   * [[golem.host.PermissionsApi.ScopeCard]].
   */
  def invoke(
    input: Input,
    scopeCard: Option[golem.host.PermissionsApi.ScopeCard] = None
  ): Future[Either[GolemReflectError, TypedInvocation[Output]]] =
    encodeInput(input) match {
      case Left(error)  => Future.successful(Left(error))
      case Right(value) =>
        transport
          .invokeAndAwait(definition.name, value, scopeCard)
          .map(_.flatMap { invocation =>
            decodeOutput(invocation.value).map(output => TypedInvocation(invocation.metadata, output))
          })
    }

  def trigger(input: Input): Either[GolemReflectError, InvocationMetadata] =
    rejectNonAwaitedStreams("trigger").flatMap(_ => encodeInput(input)).flatMap(transport.trigger(definition.name, _))

  def schedule(at: Datetime, input: Input): Either[GolemReflectError, ScheduledInvocation] =
    rejectNonAwaitedStreams("schedule")
      .flatMap(_ => encodeInput(input))
      .flatMap(transport.schedule(at, definition.name, _))

  private def encodeInput(input: Input): Either[GolemReflectError, SchemaValue] =
    try Right(definition.input.toValue(input))
    catch { case NonFatal(error) => Left(GolemReflectError.SchemaEncode(error.getMessage)) }

  private def decodeOutput(value: Option[SchemaValue]): Either[GolemReflectError, Output] =
    definition.output.metadata match {
      case OutputMetadata.Unit =>
        Either.cond(
          value.isEmpty,
          ().asInstanceOf[Output],
          GolemReflectError.SchemaDecode("unit method returned a value")
        )
      case OutputMetadata.Single(_) =>
        value
          .toRight(GolemReflectError.SchemaDecode("single-output method returned no value"))
          .flatMap(schemaValue =>
            definition.output.from.get
              .fromValue(schemaValue)
              .left
              .map(error => GolemReflectError.SchemaDecode(error.message))
          )
    }

  private def rejectNonAwaitedStreams(operation: String): Either[GolemReflectError, Unit] = {
    val outputContainsStream = definition.output.metadata match {
      case OutputMetadata.Unit          => false
      case OutputMetadata.Single(graph) => graph.containsStream
    }
    Either.cond(
      !definition.input.graph.containsStream && !outputContainsStream,
      (),
      GolemReflectError.Validation(s"$operation is unavailable for streaming method '${definition.name}'")
    )
  }
}

final case class TypedInvocation[+A](metadata: InvocationMetadata, value: A)

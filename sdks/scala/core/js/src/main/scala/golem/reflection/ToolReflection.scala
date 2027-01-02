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

import golem.host.js.JsComponentId
import golem.runtime.tool.client.ToolRpcClient
import golem.runtime.tool.host.ToolHostApi
import golem.runtime.rpc.Invocation
import golem.{Datetime, InvocationId}
import golem.schema._
import golem.schema.SchemaTypeBody._
import golem.schema.SchemaValue._
import golem.schema.wire.SchemaWire
import golem.tool._
import golem.tool.wire._
import zio.blocks.schema.json.Json

import scala.collection.immutable.ListMap
import scala.concurrent.{ExecutionContext, Future}
import scala.util.control.NonFatal

private[reflection] object ToolReflectionFailures {
  def attempt[A](call: => Either[ToolError[NamedToolError], A]): Either[ToolError[NamedToolError], A] =
    try call
    catch {
      case NonFatal(error) =>
        Left(ToolError.Rpc(RpcError.Protocol(Option(error.getMessage).getOrElse(error.toString))))
    }

  def recover[A](future: Future[Either[ToolError[NamedToolError], A]])(implicit
    ec: ExecutionContext
  ): Future[Either[ToolError[NamedToolError], A]] =
    future.transformWith {
      case scala.util.Failure(error: ToolResultDetached) => Future.failed(error)
      case outcome                                       => ToolCollectionFailures.result(Future.fromTry(outcome))
    }

  def collect[A](
    stdout: Option[ToolInputStream],
    stderr: Option[ToolInputStream],
    result: Future[Either[ToolError[NamedToolError], A]]
  )(implicit ec: ExecutionContext): Future[CollectedToolInvocation[NamedToolError, A]] =
    ToolCollectionFailures
      .result(result)
      .zip(ToolCollectionFailures.output(stdout))
      .zip(ToolCollectionFailures.output(stderr))
      .map { case ((result, stdout), stderr) =>
        CollectedToolInvocation(result, stdout, stderr)
      }

  def resultOf[A](collected: CollectedToolInvocation[NamedToolError, A]): Either[ToolError[NamedToolError], A] =
    collected.result.flatMap { result =>
      collected.stdout.left
        .map(failure => ToolError.Rpc(RpcError.Protocol(s"tool stdout failed: $failure")))
        .flatMap(_ =>
          collected.stderr.left.map(failure => ToolError.Rpc(RpcError.Protocol(s"tool stderr failed: $failure")))
        )
        .map(_ => result)
    }
}

/**
 * A selected argument in the canonical input record of a discovered command.
 */
final case class ToolArgument(
  kind: String,
  name: String,
  aliases: List[String],
  short: Option[Char],
  required: Boolean,
  default: Option[SchemaValue],
  schema: SchemaRef,
  optionalCarrier: Boolean,
  envVar: Option[String] = None
)

/** One immutable snapshot of an accessible host tool registration. */
final class ToolType private[reflection] (
  val lookupName: String,
  val definition: WitTool,
  val implementedBy: ComponentId
) {
  private val decoded = SchemaWire.schemaGraphRootsFromWit(definition.schema)
  private val graph   = decoded.graph

  val name: String    = definition.commands.nodes.head.name
  val version: String = definition.version

  private def schemaAt(index: Int): SchemaRef =
    SchemaRef(graph, decoded.at(index))

  private def optionSchema(shape: WitOptionShape): SchemaRef = shape match {
    case WitOptionShape.Scalar(index)         => schemaAt(index)
    case WitOptionShape.OptionalScalar(index) => schemaAt(index)
    case WitOptionShape.RepeatableList(item)  =>
      val inner = schemaAt(item.itemType)
      SchemaRef(inner.graph, SchemaType(ListType(inner.root)))
    case WitOptionShape.RepeatableMap(item) => schemaAt(item.mapType)
  }

  private def isRepeatable(option: WitOptionSpec): Boolean = option.shape match {
    case WitOptionShape.RepeatableList(_) | WitOptionShape.RepeatableMap(_) => true
    case _                                                                  => false
  }

  private def argument(option: WitOptionSpec): ToolArgument =
    ToolArgument(
      "option",
      option.long,
      option.aliases,
      option.short,
      option.required,
      option.default.map(SchemaWire.schemaValueFromWit),
      optionSchema(option.shape),
      !option.required && option.default.isEmpty && !isRepeatable(option),
      envVar = option.envVar
    )

  private def argument(flag: FlagSpec): ToolArgument = {
    val root = flag.shape match {
      case FlagShape.BoolFlag(_)  => SchemaType(BoolType)
      case FlagShape.CountFlag(_) => SchemaType(U32Type(None))
    }
    ToolArgument(
      "flag",
      flag.long,
      flag.aliases,
      flag.short,
      required = false,
      Some(flag.shape match {
        case FlagShape.BoolFlag(shape) => BoolValue(shape.default)
        case FlagShape.CountFlag(_)    => U32Value(0)
      }),
      SchemaRef(SchemaGraph(graph.defs, root)),
      optionalCarrier = false,
      envVar = flag.envVar
    )
  }

  /**
   * Each selected input is paired with the value JSON packing uses when the
   * input object omits it: the declared default of a scalar option or fixed
   * positional, and the implicit default of every flag. Repeatable options and
   * tails have none.
   */
  private def optionInput(option: WitOptionSpec): (ToolArgument, Option[SchemaValue]) = {
    val selected = argument(option)
    selected -> (if (isRepeatable(option)) None else selected.default)
  }

  private def flagInput(flag: FlagSpec): (ToolArgument, Option[SchemaValue]) = {
    val selected = argument(flag)
    selected -> selected.default
  }

  /** The root path is empty; aliases resolve to the canonical path. */
  def command(path: List[String]): Either[GolemReflectError, ToolCommand] = {
    val nodes    = definition.commands.nodes
    val resolved = path.foldLeft(Option((0, List.empty[Int]))) { (current, segment) =>
      current.flatMap { case (index, indices) =>
        nodes(index).subcommands.find { child =>
          nodes.lift(child).exists(node => node.name == segment || node.aliases.contains(segment))
        }.map(child => (child, indices :+ child))
      }
    }
    resolved match {
      case Some((index, indices)) =>
        val body     = nodes(index).body
        val selected = body.toList.flatMap { callable =>
          val localNames = (callable.positionals.fixed.map(_.name) ++ callable.positionals.tail.map(_.name) ++
            callable.options.flatMap(o => o.long :: o.aliases) ++ callable.flags.flatMap(f =>
              f.long :: f.aliases
            )).toSet
          val globals = (0 :: indices).flatMap { nodeIndex =>
            val node = nodes(nodeIndex)
            node.globals.options.map(optionInput) ++ node.globals.flags.map(flagInput)
          }.filterNot { case (arg, _) => (arg.name :: arg.aliases).exists(localNames.contains) }
          val positionals = callable.positionals.fixed.map { item =>
            val default = item.default.map(SchemaWire.schemaValueFromWit)
            ToolArgument(
              "positional",
              item.name,
              Nil,
              None,
              item.required,
              default,
              schemaAt(item.tpe),
              !item.required && item.default.isEmpty
            ) -> default
          }
          val tail = callable.positionals.tail.toList.map { item =>
            val inner = schemaAt(item.itemType)
            ToolArgument(
              "tail",
              item.name,
              Nil,
              None,
              item.min > 0,
              None,
              SchemaRef(inner.graph, SchemaType(ListType(inner.root))),
              optionalCarrier = false
            ) -> None
          }
          globals ++ positionals ++ tail ++ callable.options.map(optionInput) ++ callable.flags.map(flagInput)
        }
        val arguments = selected.map(_._1)
        val inputRoot = record(arguments.map { arg =>
          arg.name -> (if (arg.optionalCarrier) SchemaType(OptionType(arg.schema.root)) else arg.schema.root)
        })
        val jsonDefaults  = ListMap(selected.flatMap { case (arg, default) => default.map(arg.name -> _) }: _*)
        val canonicalPath = indices.map(nodes(_).name)
        Right(
          new ToolCommand(
            this,
            canonicalPath,
            body,
            nodes(index).subcommands.map(nodes(_).name),
            arguments,
            SchemaRef(SchemaGraph(graph.defs, inputRoot)).withJsonDefaults(jsonDefaults),
            SchemaGraph(graph.defs, inputRoot)
          )
        )
      case _ => Left(GolemReflectError.Discovery(s"Tool '$lookupName' has no command '${path.mkString(" ")}'"))
    }
  }

  private def record(fields: List[(String, SchemaType)]): SchemaType =
    SchemaType(RecordType(fields.map { case (name, root) => NamedFieldType(name, root, MetadataEnvelope.empty) }))

  def client: ReflectedToolClient = new ReflectedToolClient(this)

  private[reflection] def resultSchema(index: Int): SchemaRef = schemaAt(index)
}

object ToolType {
  private[reflection] def fromRegistered(raw: ToolHostApi.RegisteredTool): Either[GolemReflectError, ToolType] =
    try {
      if (raw.definition.commands.nodes.isEmpty)
        Left(GolemReflectError.Discovery(s"Tool '${raw.lookupName}' has no root command"))
      else Right(new ToolType(raw.lookupName, raw.definition, ComponentId.fromJs(raw.implementedBy)))
    } catch { case NonFatal(error) => Left(GolemReflectError.SchemaDecode(error.getMessage)) }
}

final class ReflectedToolClient private[reflection] (val tool: ToolType) {
  def function: ToolType                                                  = tool
  def command(path: List[String]): Either[GolemReflectError, ToolCommand] = tool.command(path)
}

/**
 * A caller-owned typed tool definition. The generated client may describe a
 * subset of the deployed tool; binding performs no discovery or compatibility
 * preflight.
 */
final class ToolClientDefinition[Client] private (
  val name: Option[String],
  createClient: String => Client
) {
  def client: Either[GolemReflectError, Client] =
    name match {
      case Some(lookupName) => create(lookupName)
      case None             => Left(GolemReflectError.Discovery("a nameless tool client definition requires a target name"))
    }

  def client(targetName: String): Either[GolemReflectError, Client] =
    create(name.getOrElse(targetName))

  private def create(lookupName: String): Either[GolemReflectError, Client] =
    if (lookupName.trim.isEmpty)
      Left(GolemReflectError.Discovery("tool client target name cannot be empty"))
    else
      try Right(createClient(lookupName))
      catch {
        case error: golem.runtime.tool.client.ToolRpcConstructionException =>
          Left(GolemReflectError.ToolRpc(error.failure))
        case NonFatal(error) =>
          Left(GolemReflectError.Discovery(Option(error.getMessage).getOrElse(error.toString)))
      }
}

object ToolClientDefinition {
  def named[Client](name: String)(createClient: String => Client): ToolClientDefinition[Client] =
    new ToolClientDefinition(Some(name), createClient)

  def unnamed[Client](createClient: String => Client): ToolClientDefinition[Client] =
    new ToolClientDefinition(None, createClient)
}

/**
 * A discovered command with a selected graph root for each declared surface.
 */
final class ToolCommand private[reflection] (
  val tool: ToolType,
  val path: List[String],
  val body: Option[WitCommandBody],
  val subcommands: List[String],
  val arguments: List[ToolArgument],
  val inputSchema: SchemaRef,
  private val wireInput: SchemaGraph
) {
  def function: ToolType = tool

  private implicit val ec: ExecutionContext = ToolInvokerRuntime.executionContext

  val promptHint: Option[String]                = body.flatMap(_.promptHint)
  val resourceRead: Option[ResourceReadSpec]    = body.flatMap(_.resourceRead)
  val result: Option[SchemaRef]                 = body.flatMap(_.result).map(spec => tool.resultSchema(spec.tpe))
  val errors: List[(String, Option[SchemaRef])] =
    body.toList.flatMap(_.errors).map(error => error.name -> error.payload.map(tool.resultSchema))

  def packJson(input: Json): Either[ToolError[Nothing], SchemaValue] =
    try
      inputSchema
        .validateJson(input)
        .left
        .map(issues => ToolError.InvalidInput(issues.map(_.message).mkString("; ")))
        .flatMap(validateConstraints)
    catch { case NonFatal(error) => Left(ToolError.InvalidInput(Option(error.getMessage).getOrElse(error.toString))) }

  private def checkedInput(value: SchemaValue): Either[ToolError[Nothing], TypedSchemaValue] =
    inputSchema
      .validateValue(value)
      .left
      .map(issues => ToolError.InvalidInput(issues.map(_.message).mkString("; ")))
      .flatMap(validateConstraints)
      .map(value => TypedSchemaValue(wireInput, value))

  private def validateConstraints(value: SchemaValue): Either[ToolError[Nothing], SchemaValue] = {
    val values = value match {
      case RecordValue(fields) => arguments.map(_.name).zip(fields).toMap
      case _                   => return Left(ToolError.InvalidInput("tool input must be a record"))
    }
    def matches(reference: WitRef): Boolean = {
      val name = reference match {
        case WitRef.Present(name) => name
        case WitRef.ValueIs(item) => item.name
      }
      val argument = arguments.find(arg => arg.name == name || arg.aliases.contains(name)).get
      val actual   = values(argument.name)
      reference match {
        case WitRef.Present(_) =>
          if (argument.kind == "flag") argument.default.exists(_ != actual)
          else if (argument.default.contains(actual)) false
          else
            actual match {
              case OptionValue(value)     => value.nonEmpty
              case ListValue(values)      => values.nonEmpty
              case FixedListValue(values) => values.nonEmpty
              case MapValue(entries)      => entries.nonEmpty
              case BoolValue(value)       => value
              case U32Value(value)        => value != 0
              case _                      => true
            }
        case WitRef.ValueIs(item) =>
          val expected                                  = SchemaWire.schemaValueFromWit(item.value)
          def matchesValue(value: SchemaValue): Boolean =
            if (value == expected) true
            else
              value match {
                case OptionValue(inner)       => inner.exists(matchesValue)
                case ListValue(elements)      => elements.exists(matchesValue)
                case FixedListValue(elements) => elements.exists(matchesValue)
                case MapValue(entries)        => entries.exists(entry => matchesValue(entry.value))
                case _                        => false
              }
          matchesValue(actual)
      }
    }
    def quant(refs: List[WitRef], all: Boolean): Boolean = if (all) refs.forall(matches) else refs.exists(matches)
    val okay                                             = body.toList.flatMap(_.constraints).forall {
      case WitConstraint.RequiresAll(refs) => quant(refs, all = true)
      case WitConstraint.RequiresAny(refs) => quant(refs, all = false)
      case WitConstraint.AllOrNone(refs)   =>
        refs.count(matches) match {
          case 0     => true
          case count => count == refs.size
        }
      case WitConstraint.MutexGroups(groups) => groups.count(group => quant(group.refs, all = true)) <= 1
      case WitConstraint.Implies(item)       =>
        !quant(item.lhs, item.lhsQuant == Quantifier.All) || quant(item.rhs, item.rhsQuant == Quantifier.All)
      case WitConstraint.Forbids(item) =>
        !quant(item.lhs, item.lhsQuant == Quantifier.All) || !quant(item.rhs, all = false)
    }
    if (okay) Right(value) else Left(ToolError.InvalidInput("tool command constraints failed"))
  }

  private[reflection] def mapFailure(failure: ToolRpcFailure): ToolError[NamedToolError] = failure match {
    case ToolRpcFailure.Shared(error)                                                    => ToolError.Rpc(error)
    case ToolRpcFailure.ProtocolError(message)                                           => ToolError.Rpc(RpcError.Protocol(message))
    case ToolRpcFailure.Denied(message)                                                  => ToolError.Rpc(RpcError.Denied(message))
    case ToolRpcFailure.NotFound(message)                                                => ToolError.Rpc(RpcError.NotFound(message))
    case ToolRpcFailure.RemoteInternalError(message)                                     => ToolError.Rpc(RpcError.RemoteInternal(message))
    case ToolRpcFailure.Cancelled(message)                                               => ToolError.Rpc(RpcError.Cancelled(message))
    case ToolRpcFailure.ResourceExhausted(message)                                       => ToolError.Rpc(RpcError.ResourceExhausted(message))
    case ToolRpcFailure.RemoteToolError(ToolInvokeError.UnknownToolError(name, payload)) =>
      errors.find(_._1 == name) match {
        case None                                                => ToolError.UnknownToolError(name, payload)
        case Some((_, None)) if payload.value != TupleValue(Nil) =>
          ToolError.MalformedRemoteOutput(s"tool error '$name' has an unexpected payload")
        case Some((_, Some(schema)))
            if !ToolGraphs.schemaShapesMatch(payload.graph, SchemaGraph(schema.graph.defs, schema.root)) ||
              schema.validateValue(payload.value).isLeft =>
          ToolError.MalformedRemoteOutput(s"tool error '$name' has a malformed payload")
        case _ => ToolError.Tool(NamedToolError(name, payload))
      }
    case ToolRpcFailure.RemoteToolError(error) => ToolError.RemoteTool(error)
  }

  private[reflection] def decodeResult(
    value: Option[SchemaValue]
  ): Either[ToolError[Nothing], Option[SchemaValue]] =
    (result, value) match {
      case (None, None)                  => Right(None)
      case (Some(schema), Some(payload)) =>
        schema
          .validateValue(payload)
          .left
          .map(issues => ToolError.MalformedRemoteOutput(issues.map(_.message).mkString("; ")))
          .map(Some(_))
      case (None, Some(_)) =>
        Left(ToolError.MalformedRemoteOutput("command that declares no result returned a value"))
      case (Some(_), None) =>
        Left(ToolError.MalformedRemoteOutput("command that declares a result returned no value"))
    }

  def invokeValue(
    value: SchemaValue,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Option[SchemaValue]]] = {
    if (body.isEmpty)
      return Future.successful(Left(ToolError.InvalidInput("selected command is a namespace and cannot be invoked")))
    if (body.exists(callable => callable.stdout.exists(_.required) || callable.stderr.exists(_.required)))
      return Future.successful(Left(ToolError.InvalidInput("command requires caller-readable output")))
    startValue(value, stdin) match {
      case Left(error)    => Future.successful(Left(error))
      case Right(started) => started.collect().map(ToolReflectionFailures.resultOf)
    }
  }

  def invokeJson(
    value: Json,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Option[Json]]] =
    packJson(value) match {
      case Left(error)   => Future.successful(Left(error))
      case Right(packed) =>
        invokeValue(packed, stdin).map(_.flatMap {
          case None         => Right(None)
          case Some(output) =>
            result.get.unpackJson(output).left.map(issue => ToolError.MalformedRemoteOutput(issue.message)).map(Some(_))
        })
    }

  def startValue(
    value: SchemaValue,
    stdin: Option[ToolInputStream] = None
  ): Either[ToolError[NamedToolError], ReflectedToolInvocation] = ToolReflectionFailures.attempt {
    if (body.isEmpty)
      Left(ToolError.InvalidInput("selected command is a namespace and cannot be invoked"))
    else if (body.exists(_.stdin.exists(_.required)) && stdin.isEmpty)
      Left(ToolError.InvalidInput("command requires stdin"))
    else
      for {
        input     <- checkedInput(value)
        transport <- ToolRpcClient.tryTransport(tool.lookupName).left.map(mapFailure)
        started   <- transport
                     .start(path, input, stdin, body.exists(_.stdout.nonEmpty), body.exists(_.stderr.nonEmpty))
                     .left
                     .map(mapFailure)
      } yield ReflectedToolInvocation(
        started.stdout,
        started.stderr,
        ToolReflectionFailures.recover(started.result.map(_.left.map(mapFailure).flatMap(decodeResult))),
        started.cancel,
        started.detach
      )
  }

  def startJson(
    value: Json,
    stdin: Option[ToolInputStream] = None
  ): Either[ToolError[NamedToolError], ReflectedToolJsonInvocation] =
    packJson(value).flatMap(startValue(_, stdin)).map { started =>
      ReflectedToolJsonInvocation(
        started.stdout,
        started.stderr,
        ToolReflectionFailures.recover(started.result.map(_.flatMap {
          case None         => Right(None)
          case Some(output) =>
            result.get.unpackJson(output).left.map(issue => ToolError.MalformedRemoteOutput(issue.message)).map(Some(_))
        })),
        started.cancel,
        started.detach
      )
    }

  def triggerValue(
    value: SchemaValue,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]]] = {
    val input = ToolReflectionFailures.attempt {
      if (body.isEmpty) Left(ToolError.InvalidInput("selected command is a namespace and cannot be invoked"))
      else if (body.exists(_.stdin.exists(_.required)) && stdin.isEmpty)
        Left(ToolError.InvalidInput("command requires stdin"))
      else checkedInput(value)
    }
    input match {
      case Left(error)   => Future.successful(Left(error))
      case Right(record) =>
        ToolRpcClient.trigger(tool.lookupName, path, record, stdin, error => Right(error)).map(_.map(valueHandle))
    }
  }

  def scheduleValue(
    at: Datetime,
    value: SchemaValue
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]]] = {
    val input = ToolReflectionFailures.attempt {
      if (body.isEmpty) Left(ToolError.InvalidInput("selected command is a namespace and cannot be invoked"))
      else if (body.exists(_.stdin.exists(_.required))) Left(ToolError.InvalidInput("scheduled command requires stdin"))
      else checkedInput(value)
    }
    input match {
      case Left(error)   => Future.successful(Left(error))
      case Right(record) =>
        ToolRpcClient.schedule(tool.lookupName, at, path, record, error => Right(error)).map(_.map(valueHandle))
    }
  }

  def getInvocation(id: InvocationId): Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]] =
    valueHandle(ToolRpcClient.get(id, error => Right(error)))

  private def valueHandle(
    handle: Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]
  ): Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]] =
    ToolRpcClient.mapAccepted(handle)(_.foreach(SchemaWire.releaseOwned(_))) {
      case Left(ToolError.Tool(error)) =>
        Left(mapFailure(ToolRpcFailure.RemoteToolError(ToolInvokeError.UnknownToolError(error.name, error.payload))))
      case Left(error)  => Left(error)
      case Right(value) => decodeResult(value)
    }

  private def jsonHandle(
    handle: Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]
  ): Invocation[Either[ToolError[NamedToolError], Option[Json]]] =
    ToolRpcClient.mapAccepted(handle)(value => value.foreach(SchemaWire.releaseOwned(_)))(_.flatMap {
      case None        => Right(None)
      case Some(value) =>
        result.get.unpackJson(value).left.map(issue => ToolError.MalformedRemoteOutput(issue.message)).map(Some(_))
    })

  def triggerJson(
    value: Json,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[Json]]]]] =
    packJson(value) match {
      case Left(error)   => Future.successful(Left(error))
      case Right(packed) => triggerValue(packed, stdin).map(_.map(jsonHandle))
    }

  def scheduleJson(
    at: Datetime,
    value: Json
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[Json]]]]] =
    packJson(value) match {
      case Left(error)   => Future.successful(Left(error))
      case Right(packed) => scheduleValue(at, packed).map(_.map(jsonHandle))
    }

  def getJsonInvocation(id: InvocationId): Invocation[Either[ToolError[NamedToolError], Option[Json]]] =
    jsonHandle(getInvocation(id))
}

final case class ReflectedToolInvocation(
  stdout: Option[ToolInputStream],
  stderr: Option[ToolInputStream],
  result: Future[Either[ToolError[NamedToolError], Option[SchemaValue]]],
  cancel: () => Unit,
  detach: () => Unit = () => ()
) {
  def collect()(implicit
    ec: ExecutionContext
  ): Future[CollectedToolInvocation[NamedToolError, Option[SchemaValue]]] =
    ToolReflectionFailures.collect(stdout, stderr, result)
}

final case class ReflectedToolJsonInvocation(
  stdout: Option[ToolInputStream],
  stderr: Option[ToolInputStream],
  result: Future[Either[ToolError[NamedToolError], Option[Json]]],
  cancel: () => Unit,
  detach: () => Unit = () => ()
) {
  def collect()(implicit
    ec: ExecutionContext
  ): Future[CollectedToolInvocation[NamedToolError, Option[Json]]] =
    ToolReflectionFailures.collect(stdout, stderr, result)
}

/**
 * Fully dynamic tool calls accept only caller-packed values. A result is the
 * bare value, without its schema, and `None` for a command that declares no
 * result: discover the tool type to interpret the value with
 * [[ToolCommand.result]].
 */
final class DynamicToolClient(val toolName: String) {
  def functionName: String                  = toolName
  private implicit val ec: ExecutionContext = ToolInvokerRuntime.executionContext

  private def mapFailure(failure: ToolRpcFailure): ToolError[NamedToolError] = failure match {
    case ToolRpcFailure.Shared(error)                                                    => ToolError.Rpc(error)
    case ToolRpcFailure.ProtocolError(message)                                           => ToolError.Rpc(RpcError.Protocol(message))
    case ToolRpcFailure.Denied(message)                                                  => ToolError.Rpc(RpcError.Denied(message))
    case ToolRpcFailure.NotFound(message)                                                => ToolError.Rpc(RpcError.NotFound(message))
    case ToolRpcFailure.RemoteInternalError(message)                                     => ToolError.Rpc(RpcError.RemoteInternal(message))
    case ToolRpcFailure.Cancelled(message)                                               => ToolError.Rpc(RpcError.Cancelled(message))
    case ToolRpcFailure.ResourceExhausted(message)                                       => ToolError.Rpc(RpcError.ResourceExhausted(message))
    case ToolRpcFailure.RemoteToolError(ToolInvokeError.UnknownToolError(name, payload)) =>
      ToolError.Tool(NamedToolError(name, payload))
    case ToolRpcFailure.RemoteToolError(error) => ToolError.RemoteTool(error)
  }

  def invoke(
    path: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Option[SchemaValue]]] =
    ToolReflectionFailures.attempt(ToolRpcClient.tryTransport(toolName).left.map(mapFailure)) match {
      case Left(failure)    => Future.successful(Left(failure))
      case Right(transport) =>
        ToolReflectionFailures.recover(
          ToolClientRuntime.invokeAndAwait(transport, path, input, stdin, error => Right(error))
        )
    }

  def start(
    path: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream] = None,
    stdout: Boolean = false,
    stderr: Boolean = false
  ): Either[ToolError[NamedToolError], DynamicToolInvocation] =
    ToolReflectionFailures.attempt(
      for {
        transport <- ToolRpcClient.tryTransport(toolName).left.map(mapFailure)
        started   <- transport.start(path, input, stdin, stdout, stderr).left.map(mapFailure)
      } yield DynamicToolInvocation(
        started.stdout,
        started.stderr,
        ToolReflectionFailures.recover(started.result.map(_.left.map(mapFailure))),
        started.cancel,
        started.detach
      )
    )

  def trigger(
    path: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream] = None
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]]] =
    ToolRpcClient.trigger(toolName, path, input, stdin, error => Right(error))

  def schedule(
    at: Datetime,
    path: List[String],
    input: TypedSchemaValue
  ): Future[Either[ToolError[NamedToolError], Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]]]] =
    ToolRpcClient.schedule(toolName, at, path, input, error => Right(error))

  def getInvocation(id: InvocationId): Invocation[Either[ToolError[NamedToolError], Option[SchemaValue]]] =
    ToolRpcClient.get(id, error => Right(error))
}

final case class DynamicToolInvocation(
  stdout: Option[ToolInputStream],
  stderr: Option[ToolInputStream],
  result: Future[Either[ToolError[NamedToolError], Option[SchemaValue]]],
  cancel: () => Unit,
  detach: () => Unit = () => ()
) {
  def collect()(implicit
    ec: ExecutionContext
  ): Future[CollectedToolInvocation[NamedToolError, Option[SchemaValue]]] =
    ToolReflectionFailures.collect(stdout, stderr, result)
}

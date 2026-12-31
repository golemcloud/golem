/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.runtime.rpc

import golem.InvocationId
import golem.concurrent.GolemExecutionContext
import golem.host.SchemaWireInterop
import golem.host.js.schema.JsSchemaValueTree
import golem.runtime.autowire.SchemaPayload
import golem.runtime.rpc.host.WasmRpcApi
import golem.schema.{AgentStreamOwnership, FromSchema, SchemaValue}
import golem.schema.wire.SchemaWire

import scala.concurrent.Future
import scala.scalajs.js
import scala.util.control.NonFatal

/** The lifecycle state of an accepted invocation. */
sealed trait InvocationStatus extends Product with Serializable

object InvocationStatus {

  /** Accepted and waiting for its turn. */
  case object Pending extends InvocationStatus

  /** Accepted and waiting for its scheduled time. */
  case object Scheduled extends InvocationStatus

  /** Started and executing. */
  case object Running extends InvocationStatus

  /** Started and waiting, for example for a promise or a timer. */
  case object Waiting extends InvocationStatus

  /** Started and waiting to retry after a failure. */
  case object Retrying extends InvocationStatus

  /**
   * Started, and Golem interrupted its agent, for example to clean up an
   * unfinished HTTP request.
   */
  case object Interrupted extends InvocationStatus

  /** Finished with a result. */
  case object Completed extends InvocationStatus

  /** Finished with a failure. */
  case object Failed extends InvocationStatus

  /** Withdrawn before it started. */
  case object Cancelled extends InvocationStatus

  /**
   * Recorded its result, then its agent failed during the invocation's
   * background work.
   */
  case object BackgroundFailed extends InvocationStatus

  private[golem] def fromHost(tag: String): InvocationStatus =
    tag match {
      case "pending"           => Pending
      case "scheduled"         => Scheduled
      case "running"           => Running
      case "waiting"           => Waiting
      case "retrying"          => Retrying
      case "interrupted"       => Interrupted
      case "completed"         => Completed
      case "failed"            => Failed
      case "cancelled"         => Cancelled
      case "background-failed" => BackgroundFailed
      case other               => throw new IllegalStateException(s"protocol-error: unknown invocation status '$other'")
    }
}

/**
 * The handle of an accepted invocation of an agent method or tool, which
 * `trigger` and `scheduleAt` return.
 *
 * The ID only locates the invocation; it is not authority. Only the caller that
 * started the invocation, or a caller with the applicable management
 * permission, can observe or cancel it; any other caller fails with
 * [[AgentRpcError.Denied]]. Store [[id]] to await the invocation from a later
 * invocation of the same agent, and rebuild the handle with [[Invocation.get]].
 * Dropping the handle, or abandoning the `Future` of [[awaitResult]], only
 * detaches: the invocation keeps running.
 *
 * Agent `trigger` and `scheduleAt` reject stream inputs or outputs and never
 * lend a scope card. Tool trigger can supply stdin; tool schedule is
 * structured-only. [[cancel]] withdraws an invocation that has not started, and
 * asks a running one to stop: its code observes the request and decides when to
 * return.
 *
 * Every operation fails with an [[AgentRpcException]] when the host reports an
 * `rpc-error`.
 */
final class Invocation[+Out] private (
  val id: InvocationId,
  backend: Invocation.Backend[Out]
) {

  /**
   * The current lifecycle state of the invocation. Fails with
   * [[AgentRpcError.NotFound]] when its agent or the invocation no longer
   * exists.
   */
  def status(): Future[InvocationStatus] = backend.status()

  /**
   * Awaits the result of the invocation, without starting, resuming or
   * resubmitting it. Fails with [[AgentRpcError.Cancelled]] when the invocation
   * was withdrawn before it started, or ended early because a cancel request
   * reached it.
   */
  def awaitResult(): Future[Out] =
    backend.awaitRaw()

  /**
   * Withdraws the invocation if it has not started yet, and returns `true`.
   * When it has started, records a cancel request, which the invocation's code
   * observes, and returns `true`, also when a request was already recorded; the
   * invocation keeps running until its code returns. Returns `false` when the
   * invocation already finished and its background work ended, or was already
   * withdrawn.
   */
  def cancel(): Future[Boolean] = backend.cancel()

  /** The handle of the same invocation, with `f` applied to its result. */
  private[golem] def mapResult[B](f: Out => B): Invocation[B] =
    flatDecode(value => Future.successful(f(value)))

  private def flatDecode[B](f: Out => Future[B]): Invocation[B] =
    new Invocation[B](
      id,
      new Invocation.Backend[B] {
        def status(): Future[InvocationStatus] = backend.status()
        def cancel(): Future[Boolean]          = backend.cancel()
        def awaitRaw(): Future[B]              = backend.awaitRaw().flatMap(f)(GolemExecutionContext.global)
      }
    )

  override def toString: String = s"Invocation($id)"
}

object Invocation {

  /** The host operations of a handle, with its result decoder. */
  private[golem] trait Backend[+Out] {
    def status(): Future[InvocationStatus]
    def awaitRaw(): Future[Out]
    def cancel(): Future[Boolean]
  }

  /**
   * Rebuilds the handle of the invocation with the given ID. Makes no remote
   * call. `Out` is the output type of the invoked method; a `Unit` method has
   * the `Unit` output.
   */
  def get[Out](id: InvocationId)(implicit decoder: FromSchema[Out]): Invocation[Out] =
    fromHost(WasmRpcApi.getInvocation(id)).flatDecode(decodeWith(decoder))

  private[golem] def apply[Out](id: InvocationId, backend: Backend[Out]): Invocation[Out] =
    new Invocation(id, backend)

  /** The handle of a host `invocation` resource. */
  private[golem] def fromHost(raw: WasmRpcApi.RawInvocation): Invocation[Option[JsSchemaValueTree]] =
    fromHostDecoded(raw)(output => Future.successful(ownedOutput(output, "agent", "an agent").toOption))

  /**
   * The value of an output with the given tag. Releases the resources in the
   * value of any other output before it throws the protocol error.
   */
  private[golem] def ownedOutput(
    output: WasmRpcApi.RawInvocationOutput,
    tag: String,
    expected: String
  ): js.UndefOr[JsSchemaValueTree] = {
    val result = output.value.asInstanceOf[js.UndefOr[JsSchemaValueTree]]
    if (output.tag != tag) {
      result.foreach { value =>
        AgentStreamOwnership.cleanup {
          SchemaWire.releaseOwned(SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(value)))
          Future.successful(())
        }
      }
      throw AgentRpcException(AgentRpcError.Protocol(s"expected $expected invocation output, got ${output.tag}"))
    }
    result
  }

  private[golem] def fromHostDecoded[Out](raw: WasmRpcApi.RawInvocation)(
    decode: WasmRpcApi.RawInvocationOutput => Future[Out],
    reject: Any => Future[Out] = error =>
      Future.failed(AgentRpcException(AgentRpcError.fromRpcError(WasmRpcApi.decodeRpcError(error))))
  ): Invocation[Out] =
    apply(
      WasmRpcApi.invocationIdFromJs(raw.id()),
      new Backend[Out] {
        def status(): Future[InvocationStatus] =
          call(raw.status()).map(InvocationStatus.fromHost)(GolemExecutionContext.global)
        def awaitRaw(): Future[Out] = {
          implicit val ec = GolemExecutionContext.global
          val awaited     =
            try golem.FutureInterop.fromPromise(raw.await_())
            catch { case NonFatal(error) => Future.failed(error) }
          awaited.transformWith {
            case scala.util.Success(output)                        => decode(output)
            case scala.util.Failure(js.JavaScriptException(error)) => reject(error)
            case scala.util.Failure(error)                         => Future.failed(error)
          }
        }
        def cancel(): Future[Boolean] = call(raw.cancel())
      }
    )

  private def call[A](promise: => js.Promise[A]): Future[A] = {
    implicit val ec = GolemExecutionContext.global
    WasmRpcApi.invocationCall(promise).flatMap {
      case Right(value) => Future.successful(value)
      case Left(error)  => Future.failed(AgentRpcException(AgentRpcError.fromRpcError(error)))
    }
  }

  private def decodeWith[Out](decoder: FromSchema[Out]): Option[JsSchemaValueTree] => Future[Out] = { result =>
    val decoded =
      try
        result match {
          case Some(tree) => SchemaPayload.decode[Out](tree)(decoder).left.map(_.message)
          case None       =>
            decoder
              .fromValue(SchemaValue.TupleValue(Nil))
              .left
              .map(_ => "Expected a return value for a non-unit method output, got none")
        }
      catch { case NonFatal(error) => Left(String.valueOf(error.getMessage)) }
    decoded.fold(error => Future.failed(new IllegalArgumentException(error)), Future.successful)
  }
}

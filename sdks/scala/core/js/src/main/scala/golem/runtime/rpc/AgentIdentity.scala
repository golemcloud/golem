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

import golem.AgentId
import golem.config.ConfigOverrideEncoder
import golem.host.js.JsAgentId
import golem.host.js.schema.JsSchemaValueTree
import golem.runtime.rpc.host.{AgentHostApi, WasmRpcApi}

import scala.concurrent.Future
import golem.concurrent.Implicits.global
import scala.util.control.NonFatal

/**
 * Makes RPC clients through the `wasm-rpc` static functions. Every client uses
 * the agent type name that the host registry reports for the requested name.
 */
private[golem] object AgentIdentity {

  /**
   * Binds the current agent. The host registry names the agent type that the
   * type tag of the returned ID belongs to; it must be `expectedTypeName`.
   */
  def bindSelf(expectedTypeName: String): Future[Either[String, RemoteAgentClient]] =
    WasmRpcApi.bindSelf().flatMap {
      case Left(error)      => Future.successful(Left(error.toString))
      case Right((id, rpc)) =>
        (try AgentHostApi.registeredAgentTypeFor(id)
        catch { case NonFatal(error) => Future.failed(error) }).map { registered =>
          val actual = registered.map(_.agentType.typeName)
          if (actual.contains(expectedTypeName))
            Right(client(expectedTypeName, rpc, Some(JsAgentId.toAgentId(id))))
          else {
            rpc.drop()
            Left(
              s"invalid-type: self binding expects $expectedTypeName, identity is ${actual.getOrElse("an unknown agent type")}"
            )
          }
        }.recoverWith { case NonFatal(error) =>
          rpc.drop()
          Future.failed(error)
        }
    }

  /** A client of the keyed agent of the constructor parameters. */
  def upsert(
    agentTypeName: String,
    constructorPayload: JsSchemaValueTree
  ): Future[Either[AgentRpcError, RemoteAgentClient]] =
    registeredTypeName(agentTypeName).flatMap {
      case Left(error)     => Future.successful(Left(error))
      case Right(typeName) =>
        WasmRpcApi
          .upsert(typeName, constructorPayload)
          .map(_.left.map(AgentRpcError.fromRpcError).map(client(typeName, _, None)))
    }

  /**
   * Creates a durable agent. Fails with [[AgentRpcException]]; a keyed create
   * of an existing key fails with [[AgentRpcError.Conflict]].
   */
  def create(
    agentTypeName: String,
    constructorPayload: JsSchemaValueTree,
    options: CreateOptions
  ): Future[RemoteAgentClient] =
    registeredTypeName(agentTypeName).flatMap {
      case Left(error)     => Future.failed(AgentRpcException(error))
      case Right(typeName) =>
        (try
          WasmRpcApi.create(
            typeName,
            constructorPayload,
            options.keyed,
            ConfigOverrideEncoder.encode(options.config),
            options.env
          )
        catch { case NonFatal(error) => Future.failed(error) }).flatMap {
          case Right((id, rpc)) => Future.successful(client(typeName, rpc, Some(JsAgentId.toAgentId(id))))
          case Left(error)      => Future.failed(AgentRpcException(AgentRpcError.fromRpcError(error)))
        }
    }

  /**
   * A client of the existing agent with the given ID. An unknown ID, or the ID
   * of an agent of another type, fails with [[AgentRpcError.NotFound]].
   */
  def getById(agentTypeName: String, agentId: AgentId): Future[Either[AgentRpcError, RemoteAgentClient]] =
    registeredTypeName(agentTypeName).flatMap {
      case Left(error)     => Future.successful(Left(error))
      case Right(typeName) =>
        WasmRpcApi
          .getById(typeName, JsAgentId.fromAgentId(agentId))
          .map(_.left.map(AgentRpcError.fromRpcError).map(client(typeName, _, Some(agentId))))
    }

  private def registeredTypeName(agentTypeName: String): Future[Either[AgentRpcError, String]] =
    AgentHostApi
      .registeredAgentType(agentTypeName)
      .map(
        _.map(_.agentType.typeName)
          .toRight(AgentRpcError.NotFound(s"Agent type '$agentTypeName' is not registered on this host"))
      )

  private def client(typeName: String, rpc: WasmRpcApi.WasmRpcClient, knownId: Option[AgentId]): RemoteAgentClient =
    RemoteAgentClient(typeName, new RemoteAgentClient.WasmRpcInvoker(rpc, knownId))
}

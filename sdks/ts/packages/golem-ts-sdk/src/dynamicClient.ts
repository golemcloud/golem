// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1

import {
  parseAgentId,
  type CancelableScheduledInvocationReceipt,
  type Datetime,
  type InvocationMetadata,
} from 'golem:agent/host@2.0.0';
import { resolveRemoteAgentFallibly, type RemoteAgentHandle } from './bridge/agent';
import { schemaValueFromWit, type SchemaValue } from './internal/schema-model';
import type { ParsedAgentId } from './agentId';
import { Uuid } from './uuid';
import type { ScopeCard } from './host/permissions';

export interface DynamicInvocation<T> {
  readonly metadata: InvocationMetadata;
  readonly value?: T;
}

export interface DynamicAgentClientSurface {
  readonly agentId: ParsedAgentId;
  method(name: string): DynamicAgentMethodSurface;
}

/** SDK-produced dynamic client with forwarding actor aliases. */
export interface DynamicAgentClientView extends DynamicAgentClientSurface {
  readonly actorId: ParsedAgentId;
}

export interface DynamicAgentMethodSurface {
  readonly name: string;
  /** Invoke and await. A `scopeCard` is borrowed for the call. */
  invokeValue(
    input: SchemaValue,
    signal?: AbortSignal,
    scopeCard?: ScopeCard,
  ): Promise<DynamicInvocation<SchemaValue>>;
  triggerValue(input: SchemaValue): InvocationMetadata;
  scheduleValue(at: Datetime, input: SchemaValue): CancelableScheduledInvocationReceipt;
}

export class DynamicAgentClient implements DynamicAgentClientView {
  readonly agentId: ParsedAgentId;
  private readonly remote: RemoteAgentHandle;

  get actorId(): ParsedAgentId {
    return this.agentId;
  }

  constructor(agentId: ParsedAgentId) {
    this.agentId = agentId;
    const [typeName, constructorValue, phantomId] = parseAgentId(agentId.value);
    this.remote = resolveRemoteAgentFallibly(
      typeName,
      schemaValueFromWit(constructorValue.value),
      phantomId === undefined ? undefined : Uuid.from(phantomId),
    );
  }

  method(name: string): DynamicAgentMethod {
    return new DynamicAgentMethod(name, this.remote);
  }
}

export class DynamicAgentMethod implements DynamicAgentMethodSurface {
  constructor(
    public readonly name: string,
    private readonly remote: RemoteAgentHandle,
  ) {}

  invokeValue(
    input: SchemaValue,
    signal?: AbortSignal,
    scopeCard?: ScopeCard,
  ): Promise<DynamicInvocation<SchemaValue>> {
    return this.remote.invokeAndAwaitWithMetadata(this.name, input, signal, scopeCard);
  }

  triggerValue(input: SchemaValue): InvocationMetadata {
    return this.remote.invokeWithMetadata(this.name, input);
  }

  scheduleValue(at: Datetime, input: SchemaValue): CancelableScheduledInvocationReceipt {
    return this.remote.scheduleCancelableWithMetadata(at, this.name, input);
  }
}

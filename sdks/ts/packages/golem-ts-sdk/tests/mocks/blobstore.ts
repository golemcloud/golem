export class IncomingValue {
  constructor(private readonly bytes: Uint8Array) {}

  incomingValueConsumeSync(): Uint8Array {
    return this.bytes;
  }
}

export class OutgoingValue {
  bytes: Uint8Array = new Uint8Array(0);

  static newOutgoingValue(): OutgoingValue {
    return new OutgoingValue();
  }

  outgoingValueWriteBody(data: AsyncIterable<number>): void {
    __blobTestState.lastOutgoingBody = data;
    this.bytes = Uint8Array.from(data as AsyncIterable<number> & Iterable<number>);
  }
}

export class StreamObjectNames {
  constructor(private remaining: string[]) {}

  async *[Symbol.asyncIterator](): AsyncIterableIterator<string> {
    while (this.remaining.length > 0) {
      yield this.remaining.shift()!;
    }
  }

  readStreamObjectNames(len: bigint): [string[], boolean] {
    const take = this.remaining.splice(0, Number(len));
    return [take, this.remaining.length === 0];
  }

  skipStreamObjectNames(num: bigint): [bigint, boolean] {
    const n = Math.min(Number(num), this.remaining.length);
    this.remaining.splice(0, n);
    return [BigInt(n), this.remaining.length === 0];
  }
}

export const __blobTestState = {
  containers: new Map<string, Container>(),
  lastOutgoingBody: undefined as AsyncIterable<number> | undefined,
};

export class Container {
  objects = new Map<string, Uint8Array>();

  constructor(readonly cname: string) {}

  name(): string {
    return this.cname;
  }

  info(): { name: string; createdAt: bigint } {
    return { name: this.cname, createdAt: 1000n };
  }

  async getData(name: string, start: bigint, end: bigint): Promise<IncomingValue> {
    const data = this.objects.get(name);
    if (data === undefined) throw new Error('no such object');
    return new IncomingValue(data.subarray(Number(start), Number(end) + 1));
  }

  async writeData(name: string, value: OutgoingValue): Promise<void> {
    this.objects.set(name, value.bytes);
  }

  async listObjects(): Promise<StreamObjectNames> {
    return new StreamObjectNames(Array.from(this.objects.keys()));
  }

  async deleteObject(name: string): Promise<void> {
    this.objects.delete(name);
  }

  async deleteObjects(names: string[]): Promise<void> {
    for (const name of names) this.objects.delete(name);
  }

  async hasObject(name: string): Promise<boolean> {
    return this.objects.has(name);
  }

  async objectInfo(name: string): Promise<{
    name: string;
    container: string;
    createdAt: bigint;
    size: bigint;
  }> {
    const data = this.objects.get(name);
    if (data === undefined) throw new Error('no such object');
    return { name, container: this.cname, createdAt: 2000n, size: BigInt(data.length) };
  }

  async clear(): Promise<void> {
    this.objects.clear();
  }
}

export async function createContainer(name: string): Promise<Container> {
  const existing = __blobTestState.containers.get(name);
  if (existing !== undefined) return existing;
  const container = new Container(name);
  __blobTestState.containers.set(name, container);
  return container;
}

export async function getContainer(name: string): Promise<Container> {
  const container = __blobTestState.containers.get(name);
  if (container === undefined) throw new Error('no such container');
  return container;
}

export async function deleteContainer(name: string): Promise<void> {
  __blobTestState.containers.delete(name);
}

export async function containerExists(name: string): Promise<boolean> {
  return __blobTestState.containers.has(name);
}

export async function copyObject(): Promise<void> {}

export async function moveObject(): Promise<void> {}

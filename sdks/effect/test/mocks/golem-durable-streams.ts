export class DurableStreamReader {
  static open(): Promise<DurableStreamReader> {
    throw new Error("DurableStreamReader not mocked")
  }
}

export class DurableStreamWriter {
  static open(): Promise<DurableStreamWriter> {
    throw new Error("DurableStreamWriter not mocked")
  }
}

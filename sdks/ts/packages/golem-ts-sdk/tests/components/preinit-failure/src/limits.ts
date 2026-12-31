interface Limits {
  retries: number;
}

export function readLimits(source: { retries?: number }): Limits {
  if (source.retries === undefined) {
    throw new TypeError('retries are missing');
  }
  return { retries: source.retries };
}

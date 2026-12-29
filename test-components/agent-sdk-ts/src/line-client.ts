// A `node:net` client of a line-protocol peer. It sends each request as one line and reads one
// reply line for it. When the connection fails, the client keeps the error, connects again and
// sends the request again, as a driver does after any network error. The executor tests crash
// the agent between a request and its reply, and the benchmark TCP workload reuses the agent.
import dns from 'node:dns';
import net from 'node:net';
import { z } from 'zod';
import { defineAgent, method, Result, s } from '@golemcloud/golem-ts-sdk';

/** The connection attempts for one request: the first connection and two reconnects. */
const ATTEMPTS_PER_REQUEST = 3;

const LineSession = z.object({
    /** One reply line per request, in request order. */
    replies: z.array(z.string()),
    /** The errors of the failed attempts, as `node:net` reports them. */
    errors: z.array(z.string()),
    /** The connections that the client opened. */
    connections: s.u32(),
});

export const LineClient = defineAgent({
    name: 'LineClient',
    id: { name: z.string() },
    methods: {
        exchange: method({
            input: { host: z.string(), port: s.u16(), requests: z.array(z.string()) },
            returns: s.result(LineSession, z.string()),
        }),
    },
});

/**
 * Resolves the peer's hostname with the host resolver. The `node:dns` `lookup` of the runtime
 * answers `localhost` itself, so the executor sees no lookup and a hostname grant does not
 * admit the connect; `resolve4` always asks the host.
 */
function hostLookup(
    hostname: string,
    options: dns.LookupOptions,
    callback: (error: Error | null, address: string | dns.LookupAddress[], family?: number) => void,
) {
    dns.resolve4(hostname, (error, addresses) => {
        if (error) {
            callback(error, '');
        } else if (options.all) {
            callback(null, addresses.map((address) => ({ address, family: 4 })));
        } else {
            callback(null, addresses[0] ?? '', 4);
        }
    });
}

class Connection {
    private buffered = '';
    private failure: Error | undefined;
    private onLine: ((line: string) => void) | undefined;
    private onFailure: ((error: Error) => void) | undefined;

    private constructor(private readonly socket: net.Socket) {
        socket.setEncoding('utf8');
        socket.on('data', (chunk: string) => {
            this.buffered += chunk;
            this.deliver();
        });
        socket.on('error', (error) => this.fail(error));
        socket.on('close', () => this.fail(new Error('the peer closed the connection before the reply')));
    }

    static open(host: string, port: number): Promise<Connection> {
        return new Promise((resolve, reject) => {
            const connection = new Connection(net.createConnection({ host, port, lookup: hostLookup }));
            connection.onFailure = reject;
            connection.socket.once('connect', () => {
                connection.onFailure = undefined;
                resolve(connection);
            });
        });
    }

    request(request: string): Promise<string> {
        return new Promise((resolve, reject) => {
            if (this.failure) {
                reject(this.failure);
                return;
            }
            this.onLine = resolve;
            this.onFailure = reject;
            this.socket.write(`${request}\n`);
            this.deliver();
        });
    }

    close() {
        this.socket.destroy();
    }

    private deliver() {
        const end = this.buffered.indexOf('\n');
        if (end < 0 || !this.onLine) return;
        const line = this.buffered.slice(0, end);
        this.buffered = this.buffered.slice(end + 1);
        const onLine = this.onLine;
        this.onLine = undefined;
        this.onFailure = undefined;
        onLine(line);
    }

    private fail(error: Error) {
        this.failure ??= error;
        const onFailure = this.onFailure;
        this.onLine = undefined;
        this.onFailure = undefined;
        onFailure?.(this.failure);
    }
}

function describe(error: unknown): string {
    if (error instanceof Error) {
        const code = (error as NodeJS.ErrnoException).code;
        return `${code ?? error.name}: ${error.message}`;
    }
    return String(error);
}

export const LineClientImpl = LineClient.implement({
    init: () => ({}),
    methods: {
        async exchange({ host, port, requests }) {
            const session = { replies: [] as string[], errors: [] as string[], connections: 0 };
            let connection: Connection | undefined;
            for (const request of requests) {
                for (let attempt = 1; ; attempt++) {
                    try {
                        if (!connection) {
                            connection = await Connection.open(host, port);
                            session.connections++;
                        }
                        session.replies.push(await connection.request(request));
                        break;
                    } catch (error) {
                        session.errors.push(describe(error));
                        connection?.close();
                        connection = undefined;
                        if (attempt === ATTEMPTS_PER_REQUEST) {
                            return Result.err(`request ${request} failed ${attempt} times: ${JSON.stringify(session.errors)}`);
                        }
                    }
                }
            }
            connection?.close();
            return Result.ok(session);
        },
    },
});

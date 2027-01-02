import { createServer } from 'node:http';

const { name } = await import('./lazy-imports/b');
createServer((_req, res) => res.end(name)).listen(3000);

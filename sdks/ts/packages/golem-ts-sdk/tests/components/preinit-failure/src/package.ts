import { sha256 } from '@noble/hashes/sha2';

const key: unknown = JSON.parse('5');
console.log(sha256(key as Uint8Array));

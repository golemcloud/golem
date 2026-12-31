import { randomUUID } from 'node:crypto';
import { evaluations } from './evaluations.js';

export const evaluation = randomUUID();
evaluations.push(evaluation);

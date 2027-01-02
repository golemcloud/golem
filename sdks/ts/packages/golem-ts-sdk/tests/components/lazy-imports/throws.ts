import { note } from './shared';
note('throws');
throw new Error('optional dependency is unavailable');

import { note } from './shared';
note('b');
export const name = 'b';
export const nested = () => import('./c');

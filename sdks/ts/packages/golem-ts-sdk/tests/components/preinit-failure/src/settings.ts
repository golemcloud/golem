import { getConfigValue } from 'golem:agent/host@2.0.0';
import { boolean } from './graph';

interface Settings {
  verbose: unknown;
}
export const settings: Settings = { verbose: getConfigValue(['verbose'], boolean) };

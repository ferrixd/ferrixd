/** What message encryption needs, loaded only where it is used. */

import type { IrcClient } from '../irc/client';
import { ServerDirectory } from './directory';
import { Engine, type EngineOptions } from './engine';
import { Mls } from './mls';
import { BrowserStore } from './store';

export interface Loaded {
  engine: Engine;
  directory: Pick<ServerDirectory, 'devices' | 'dispose'>;
}

export async function loadEngine(client: IrcClient, name: string, options: EngineOptions & { devices: (account: string) => void; closed: () => void }): Promise<Loaded> {
  const [mls, store] = await Promise.all([Mls.load(), BrowserStore.open(name, options.closed)]);
  let engine: Engine | null = null;
  const directory = new ServerDirectory(client, {
    changed: options.devices,
    mail: () => void engine?.receive().catch((err: unknown) => console.warn('Could not fetch encryption handshakes', err)),
  });
  engine = new Engine(mls, store, directory, options);
  return { engine, directory };
}

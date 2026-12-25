/** A key directory and mailbox in memory, as the server keeps them. */

import { type EngineOptions, type Bundle, type Directory, Engine, type Letter } from '../src/e2ee/engine';
import { Mls } from '../src/e2ee/mls';
import { MemoryStore } from '../src/e2ee/store';
import { type Content, type Place, dmPlace } from '../src/e2ee/wire';

export class Network {
  readonly records = new Map<string, Bundle>();
  readonly mailbox = new Map<string, Letter[]>();
  /** Everything a server got to see. */
  readonly seen: string[] = [];
  private next = 0;

  directory(account: string): Directory {
    return {
      devices: (accounts) => Promise.resolve(new Map(accounts.map((a) => [a, this.of(a).map(([name, b]) => ({ device: name.slice(a.length + 1), key: b.identity_key }))]))),
      fetch: (a, device) => {
        const bundle = this.records.get(`${a}/${device}`);
        return Promise.resolve(bundle ? { ...bundle, prekeys: bundle.prekeys.splice(0, 1) } : null);
      },
      publish: (device, bundle) => {
        this.seen.push(JSON.stringify(bundle));
        this.records.set(`${account}/${device}`, structuredClone(bundle));
        return Promise.resolve();
      },
      addPrekeys: (device, keys) => {
        this.records.get(`${account}/${device}`)?.prekeys.push(...keys);
        return Promise.resolve();
      },
      remove: (device) => {
        this.records.delete(`${account}/${device}`);
        this.mailbox.delete(`${account}/${device}`);
        return Promise.resolve();
      },
      send: (to, data) => {
        this.seen.push(data);
        for (const name of to) this.mailbox.set(name, [...(this.mailbox.get(name) ?? []), { id: String(++this.next), sender: account, data }]);
        return Promise.resolve();
      },
      mail: (device) => Promise.resolve({ letters: [...(this.mailbox.get(`${account}/${device}`) ?? [])], more: false, prekeys: this.records.get(`${account}/${device}`)?.prekeys.length ?? 0 }),
      acknowledge: (device, ids) => {
        const name = `${account}/${device}`;
        this.mailbox.set(name, (this.mailbox.get(name) ?? []).filter((l) => !ids.includes(l.id)));
        return Promise.resolve();
      },
    };
  }

  of(account: string): [string, Bundle][] {
    return [...this.records].filter(([name]) => name.startsWith(`${account}/`));
  }
}

type Device = Engine & { store: MemoryStore };

let mls: Promise<Mls> | undefined;

/** A device of `account`, started. */
export async function device(network: Network, account: string, options: Partial<EngineOptions> = {}, store = new MemoryStore()): Promise<Device> {
  mls ??= Mls.load();
  const engine = new Engine(await mls, store, network.directory(account), { account, ...options });
  await engine.start();
  return engine as Device;
}

/** A second device of the account of `by`, approved. */
export async function approved(network: Network, account: string, by: Engine): Promise<Device> {
  const added = await device(network, account);
  const { device: id } = await idOf(added);
  if (!(await by.approve(id, await added.code()))) throw new Error('not approved');
  await added.receive();
  return added;
}

export const idOf = async (engine: Engine): Promise<{ device: string; key: { pub: string; secret: string } }> => (await engine.store.get('me'))!;

let ids = 0;
export const at = (account: string, to: Place, id = `m${++ids}`) => ({ account, to, id, time: Date.now(), nick: account });

export const say = (from: Engine, to: Place, text: string, accounts: string[], more: Partial<Content> = {}): Promise<string> => from.seal({ to, text, ...more }, accounts, typeof to !== 'string');

export const AB = dmPlace('alice', 'bob');

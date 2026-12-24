/**
 * People the user does not want to hear from. The client hides what they
 * send; for direct messages it also tells the server (`SILENCE`), which then
 * does not deliver them at all. The list belongs to an account (guests share
 * one) and stays in this browser.
 */

import { effect, signal } from '@bquery/bquery/reactive';

import type { IrcClient } from './irc/client';
import { read, write } from './remember';

const STORAGE_KEY = 'ferrix.ignored';

export interface Ignored {
  nick: string;
  /** Known when they were logged in: then a new nick does not help them. */
  account?: string;
}

function load(owner: string): Ignored[] | undefined {
  const all = read(STORAGE_KEY);
  if (typeof all !== 'object' || all === null || !Object.hasOwn(all, owner)) return undefined;
  const list = (all as Record<string, unknown>)[owner];
  if (!Array.isArray(list)) return undefined;
  return list.flatMap((p: unknown): Ignored[] => {
    const { nick, account } = (p ?? {}) as Record<string, unknown>;
    if (typeof nick !== 'string' || !nick) return [];
    return [{ nick, ...(typeof account === 'string' ? { account } : {}) }];
  });
}

export class IgnoreList {
  readonly people = signal<Ignored[]>([]);
  /** Whose list it is: the folded account name, or '' for a guest. */
  private owner = '';
  /** This connection has been a guest's so far. */
  private guest = false;
  /** The masks this connection has silenced on the server. */
  private readonly silenced = new Set<string>();

  constructor(private readonly client: IrcClient) {
    this.people.value = load('') ?? [];
    effect(() => {
      const owner = client.account.value ? client.fold(client.account.value) : '';
      // (Offline there is no account; the list stays what it was.)
      const connected = client.state.value === 'connected';
      if (!connected) this.silenced.clear();
      else if (owner !== this.owner) this.change(owner);
      this.guest = connected && !owner;
    });
  }

  /** Whether what `nick` (logged in as `account`, if known) sends is hidden. */
  has(nick: string | undefined, account?: string): boolean {
    if (!nick || !this.people.peek().length) return false;
    const { client } = this;
    if (client.fold(nick) === client.fold(client.nick.peek())) return false;
    return this.people.peek().some((p) => {
      if (p.account && account) return client.fold(p.account) === client.fold(account);
      return client.fold(p.nick) === client.fold(nick);
    });
  }

  add(nick: string, account?: string): void {
    if (this.has(nick, account)) return;
    this.save([...this.people.peek(), { nick, ...(account ? { account } : {}) }]);
  }

  remove(nick: string, account?: string): void {
    const { client } = this;
    this.save(this.people.peek().filter((p) => client.fold(p.nick) !== client.fold(nick) && !(p.account && account && client.fold(p.account) === client.fold(account))));
  }

  /** An ignored person has a new nick. */
  renamed(from: string, to: string, account?: string): void {
    if (!this.has(from, account)) return;
    const { client } = this;
    this.save(this.people.peek().map((p) => (client.fold(p.nick) === client.fold(from) || (p.account && account && client.fold(p.account) === client.fold(account)) ? { ...p, nick: to } : p)));
  }

  /** Tell the server whose direct messages not to deliver (after a welcome:
   * it forgets the list with the connection). */
  sync(): void {
    const { client } = this;
    const limit = Number(client.isupport.get('SILENCE')) || 0;
    if (!limit || client.state.peek() !== 'connected') return;
    const wanted = new Set(this.people.peek().slice(-limit).map((p) => `${p.nick}!*@*`));
    for (const mask of this.silenced) {
      if (wanted.has(mask)) continue;
      client.send('SILENCE', [`-${mask}`]);
      this.silenced.delete(mask);
    }
    for (const mask of wanted) {
      if (this.silenced.has(mask)) continue;
      client.send('SILENCE', [`+${mask}`]);
      this.silenced.add(mask);
    }
  }

  private change(owner: string): void {
    // A guest who registers takes the list along. (Not whoever logs in where
    // a guest was before.)
    const list = load(owner) ?? (this.guest ? this.people.peek() : []);
    this.owner = owner;
    this.people.value = list;
  }

  private save(people: Ignored[]): void {
    this.people.value = people;
    const all = read(STORAGE_KEY);
    write(STORAGE_KEY, { ...(typeof all === 'object' && all !== null ? all : {}), [this.owner]: people });
    this.sync();
  }
}

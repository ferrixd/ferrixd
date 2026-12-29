/**
 * Who is away. The server only reports changes (`away-notify`), so the state
 * at the time of joining has to be asked for: once per connection, and only
 * for a channel that is looked at. A large channel is not asked for as a
 * whole; the member list asks for the people it shows.
 */

import type { IrcClient } from './irc/client';
import type { Message } from './irc/message';
import type { Buffer, Member } from './state';

/** Channels up to this size are asked for at once. */
export const WHO_MAX = 500;
/** `WHOX` fields: token, channel, nick, flags, account (`0` for none). */
const WHO_FIELDS = '%tcnfa,913';
/** Nicks per `USERHOST`. */
const USERHOST_MAX = 5;

export class Presence {
  /** Channels and nicks asked for on this connection. */
  private readonly asked = new Set<string>();
  private waiting: string[] = [];
  private busy = false;

  constructor(
    private readonly client: IrcClient,
    private readonly buffers: () => readonly Buffer[],
  ) {}

  /** A new connection knows nothing yet. */
  reset(): void {
    this.asked.clear();
    this.waiting = [];
  }

  /** I joined `channel` (again): nobody told us who went away meanwhile. */
  forget(channel: string): void {
    this.asked.delete(this.client.fold(channel));
    // (Nor the people of a large channel, who were asked for by nick.)
    for (const name of this.asked) if (!this.client.isChannel(name)) this.asked.delete(name);
  }

  /** `buffer` is shown: find out who of its members is away. */
  look(buffer: Buffer): void {
    const { client } = this;
    const name = buffer.name.peek();
    const size = buffer.members.peek().size;
    if (buffer.kind !== 'channel' || !buffer.joined.peek() || !size || size > WHO_MAX) return;
    if (!client.has('labeled-response') || !client.isupport.has('WHOX') || !this.once(name)) return;
    void this.ask(buffer);
  }

  /** Find out who of the members of `buffer` is away, and their accounts. */
  async ask(buffer: Buffer): Promise<void> {
    if (!this.client.isupport.has('WHOX')) return;
    this.learn(buffer, await this.client.request('WHO', [buffer.name.peek(), WHO_FIELDS], {}, { quiet: true }));
  }

  /** These members of a large channel are in view. */
  members(buffer: Buffer, nicks: readonly string[]): void {
    if (buffer.members.peek().size <= WHO_MAX || !this.client.has('labeled-response')) return;
    this.waiting.push(...nicks.filter((nick) => this.once(nick)));
    void this.work();
  }

  private once(name: string): boolean {
    const key = this.client.fold(name);
    if (this.asked.has(key) || this.client.state.peek() !== 'connected') return false;
    this.asked.add(key);
    return true;
  }

  /** One request at a time, so messages are not held up behind them. */
  private async work(): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    try {
      while (this.waiting.length) {
        // (The newest first: that is where the list is now.)
        const nicks = this.waiting.splice(-USERHOST_MAX);
        const answer = await this.client.request('USERHOST', nicks, {}, { quiet: true });
        const away = new Map<string, Partial<Member>>();
        for (const entry of answer.flatMap((m) => (m.command === '302' ? (m.params.at(-1) ?? '').split(' ') : []))) {
          const [, nick, flag] = /^([^=*]+)\*?=([-+])/.exec(entry) ?? [];
          if (nick) away.set(this.client.fold(nick), { away: flag === '-' });
        }
        for (const buffer of this.buffers()) this.apply(buffer, away);
      }
    } finally {
      this.busy = false;
    }
  }

  private learn(buffer: Buffer, answer: readonly Message[]): void {
    const found = new Map<string, Partial<Member>>();
    for (const m of answer) {
      const [, , , nick = '', flags = '', account = '0'] = m.params;
      if (m.command === '354') found.set(this.client.fold(nick), { away: flags.startsWith('G'), account: account === '0' ? '' : account });
    }
    this.apply(buffer, found);
  }

  private apply(buffer: Buffer, found: ReadonlyMap<string, Partial<Member>>): void {
    const members = buffer.members.peek();
    const changes = [...found].flatMap(([key, now]) => {
      const member = members.get(key);
      if (!member || (member.away === now.away && (now.account === undefined || (member.account ?? '') === now.account))) return [];
      return [[key, { ...member, ...now }] as const];
    });
    if (changes.length) buffer.setMembers((m) => changes.forEach(([key, member]) => m.set(key, member)));
  }
}

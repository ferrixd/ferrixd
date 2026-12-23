/** A minimal IRC client: the other people in the browser tests. */

import { type Socket, connect } from 'node:net';

export class IrcUser {
  private buffer = '';
  readonly lines: string[] = [];
  private readonly waiting = new Set<() => void>();

  private readonly socket: Socket;
  readonly nick: string;

  private constructor(socket: Socket, nick: string) {
    this.socket = socket;
    this.nick = nick;
    socket.setEncoding('utf8');
    socket.on('error', () => undefined);
    socket.on('data', (chunk: string) => {
      this.buffer += chunk;
      const lines = this.buffer.split(/\r?\n/);
      this.buffer = lines.pop() ?? '';
      for (const line of lines) {
        const ping = /^(?:@\S+ )?(?::\S+ )?PING (.*)$/.exec(line);
        if (ping) this.send(`PONG ${ping[1]}`);
        this.lines.push(line);
      }
      for (const wake of [...this.waiting]) wake();
    });
  }

  static async connect(port: number, nick: string, ...channels: string[]): Promise<IrcUser> {
    const socket = connect({ host: '127.0.0.1', port });
    const user = new IrcUser(socket, nick);
    user.send('CAP REQ :message-tags server-time echo-message batch', `NICK ${nick}`, `USER ${nick} 0 * :${nick}`, 'CAP END');
    await user.expect(/ 001 /);
    for (const channel of channels) {
      user.send(`JOIN ${channel}`);
      await user.expect(new RegExp(` 366 \\S+ ${channel} `));
    }
    return user;
  }

  send(...lines: string[]): void {
    this.socket.write(lines.map((l) => `${l}\r\n`).join(''));
  }

  /** The first line (seen already or still to come) that matches. */
  async expect(pattern: RegExp, timeoutMs = 10_000): Promise<string> {
    const until = Date.now() + timeoutMs;
    let from = 0;
    for (;;) {
      for (; from < this.lines.length; from++) if (pattern.test(this.lines[from]!)) return this.lines[from]!;
      const left = until - Date.now();
      if (left <= 0) throw new Error(`${this.nick}: no line matches ${pattern}; last lines:\n${this.lines.slice(-10).join('\n')}`);
      await new Promise<void>((resolve) => {
        const wake = () => {
          clearTimeout(timer);
          this.waiting.delete(wake);
          resolve();
        };
        const timer = setTimeout(wake, left);
        this.waiting.add(wake);
      });
    }
  }

  /** Say `text` and return the message ID the server gave it. */
  async say(target: string, text: string, tags = ''): Promise<string> {
    const from = this.lines.length;
    this.send(`${tags ? `@${tags} ` : ''}PRIVMSG ${target} :${text}`);
    const escaped = text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const pattern = new RegExp(`msgid=([^; ]+).* PRIVMSG \\S+ :${escaped}$`);
    for (let i = 0; i < 100; i++) {
      const line = this.lines.slice(from).find((l) => pattern.test(l));
      if (line) return pattern.exec(line)![1]!;
      await new Promise((r) => setTimeout(r, 50));
    }
    throw new Error(`${this.nick}: no echo of "${text}"`);
  }

  close(): void {
    this.socket.destroy();
  }
}

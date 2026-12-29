/**
 * A real ferrixd for the browser tests: its own directory, database and
 * ports, serving the built client from `dist/`.
 *
 * `FERRIXD_BINARY` names the server (default: the workspace's release build,
 * else its debug build), `FERRIXD_WEB_ROOT` the client (default: `dist/`).
 */

import { type ChildProcess, spawn } from 'node:child_process';
import { closeSync, existsSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const HERE = import.meta.dirname;
const WORKSPACE = resolve(HERE, '../..');

function binary(): string {
  const candidates = [process.env.FERRIXD_BINARY, join(WORKSPACE, 'target/release/ferrixd'), join(WORKSPACE, 'target/debug/ferrixd')];
  const found = candidates.find((path) => path && existsSync(path));
  if (!found) throw new Error('No ferrixd binary: run `cargo build --release -p ferrixd`, or set FERRIXD_BINARY');
  return resolve(found);
}

function webRoot(): string {
  const root = resolve(process.env.FERRIXD_WEB_ROOT ?? join(HERE, '../dist'));
  if (!existsSync(join(root, 'index.html'))) throw new Error(`No built client in ${root}: run \`npm run build\``);
  return root;
}

const config = (dir: string, port: number, extra: string, registration: string) => `
[server]
name = "e2e.ferrixd.local"
network = "TestNet"
tls_bind = "127.0.0.1:${port + 1}"
plain_bind = "127.0.0.1:${port + 2}"

[tls]
self_signed_dev = true

[limits]
max_clients_per_ip = 1000
recv_burst = 5000
recv_rate = 5000
history_len = 4000

[persistence]
path = "${dir}/ferrixd.db"

[multiclient]
enabled = true
max_connections = 8

[account_registration]
max_per_ip_per_hour = 1000
${registration}

[web]
bind = "127.0.0.1:${port}"
tls = false
client = true
public_url = "http://localhost:${port}"
root = "${webRoot()}"

[filehost]
enabled = true
uploads_per_hour = 1000
[filehost.storage]
kind = "local"
path = "${dir}/uploads"

[calls]
enabled = true
group_calls = true
require_account = false
offers_per_minute = 100
invites_per_minute = 100
${extra}
`;

function listening(port: number): Promise<boolean> {
  return new Promise((done) => {
    const socket = createConnection({ host: '127.0.0.1', port });
    socket.once('connect', () => {
      socket.destroy();
      done(true);
    });
    socket.once('error', () => done(false));
  });
}

export class Ferrixd {
  private process: ChildProcess | null = null;
  readonly dir = mkdtempSync(join(tmpdir(), 'ferrixd-e2e-'));
  private readonly file = join(this.dir, 'ferrixd.toml');
  readonly port: number;
  private readonly extra: string;

  /** `registration`: more settings for `[account_registration]`. */
  constructor(port: number, extra = '', registration = '') {
    this.port = port;
    this.extra = extra;
    writeFileSync(this.file, config(this.dir, port, extra, registration));
  }

  /** Other settings for `[account_registration]`, without a restart. */
  reload(registration: string): void {
    writeFileSync(this.file, config(this.dir, this.port, this.extra, registration));
    this.process?.kill('SIGHUP');
  }

  /** Browsers treat `localhost` as a secure context: microphone, passkeys,
   * service worker and Web Crypto work without a certificate. */
  get url(): string {
    return `http://localhost:${this.port}/`;
  }

  get ircPort(): number {
    return this.port + 2;
  }

  get pid(): number {
    return this.process?.pid ?? 0;
  }

  log(): string {
    return readFileSync(join(this.dir, 'server.log'), 'utf8');
  }

  async start(): Promise<void> {
    if (await listening(this.port)) throw new Error(`Port ${this.port} is in use`);
    const log = openSync(join(this.dir, 'server.log'), 'a');
    const child = spawn(binary(), ['-c', this.file, '--log', 'info'], { cwd: this.dir, stdio: ['ignore', log, log] });
    // The child has its own copy.
    closeSync(log);
    this.process = child;
    // (A new database has taken 7 s on a CI machine with a slow disk.)
    const deadline = Date.now() + 25_000;
    while (Date.now() < deadline) {
      if (child.exitCode !== null) throw new Error(`ferrixd exited:\n${this.log()}`);
      if ((await listening(this.port)) && (await listening(this.ircPort))) return;
      await new Promise((r) => setTimeout(r, 100));
    }
    await this.stop();
    throw new Error(`ferrixd did not start:\n${this.log()}`);
  }

  /** Stop the server; its data stays for the next `start`. */
  async stop(): Promise<void> {
    const child = this.process;
    this.process = null;
    if (!child || child.exitCode !== null) return;
    const gone = new Promise((r) => child.once('exit', r));
    child.kill('SIGTERM');
    const timer = setTimeout(() => child.kill('SIGKILL'), 10_000);
    await gone;
    clearTimeout(timer);
  }

  async destroy(): Promise<void> {
    await this.stop();
    rmSync(this.dir, { recursive: true, force: true });
  }
}

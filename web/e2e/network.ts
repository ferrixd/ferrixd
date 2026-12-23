/**
 * A worse network between browsers, without touching the machine's own: all
 * media goes through UDP relays that delay, lose and throttle packets.
 *
 * Each media address of a browser gets a relay port. Browsers are told the
 * others' relay ports instead of their addresses (`rewrite`, applied to the
 * ICE candidates), and see packets come from there, so both directions pass.
 */

import { type Socket, createSocket } from 'node:dgram';

import type { BrowserContext } from '@playwright/test';

export interface Profile {
  /** One way, in milliseconds. */
  delay: number;
  /** The delay varies by up to this much, either way. */
  jitter: number;
  /** Share of packets lost, 0 to 1. */
  loss: number;
  /** Per media port and direction: in a mesh call a browser has one for
   * each other person, so its connections do not share this. */
  kbps: number;
}

/** What a full queue holds, in milliseconds of sending. */
const QUEUE_MS = 300;

interface Relay {
  socket: Socket;
  port: number;
  /** When its line is free again. */
  free: number;
  /** Delivery stays in order: jitter delays, it does not reorder. */
  last: number;
  cut: boolean;
}

export class Network {
  private readonly relays = new Map<string, Promise<Relay>>();
  private readonly timers = new Set<NodeJS.Timeout>();
  private profile: Profile;
  /** Nothing gets through. */
  down = false;

  constructor(profile: Profile) {
    this.profile = profile;
  }

  /** The relay that stands for the browser at `ip`:`port`. */
  private relay(ip: string, port: number): Promise<Relay> {
    const key = `${ip}:${port}`;
    const known = this.relays.get(key);
    if (known) return known;
    const made = new Promise<Relay>((resolve, reject) => {
      const socket = createSocket('udp4');
      const relay: Relay = { socket, port: 0, free: 0, last: 0, cut: false };
      socket.on('error', reject);
      // To the browser behind this relay, from the one that sent it.
      socket.on('message', (data, from) => void this.relay(from.address, from.port).then((sender) => this.forward(data, sender, relay, ip, port)));
      socket.bind(0, ip, () => {
        relay.port = socket.address().port;
        resolve(relay);
      });
    });
    this.relays.set(key, made);
    return made;
  }

  private forward(data: Buffer, sender: Relay, receiver: Relay, ip: string, port: number): void {
    const { delay, jitter, loss, kbps } = this.profile;
    if (this.down || sender.cut || receiver.cut || Math.random() < loss) return;
    const now = performance.now();
    const free = Math.max(now, receiver.free);
    if (free - now > QUEUE_MS) return;
    receiver.free = free + (data.length * 8) / kbps;
    receiver.last = Math.max(receiver.last, receiver.free + delay + (Math.random() * 2 - 1) * jitter);
    const timer = setTimeout(() => {
      this.timers.delete(timer);
      if (!this.closed) sender.socket.send(data, port, ip);
    }, receiver.last - now);
    this.timers.add(timer);
  }

  /** Every address used so far is gone, as after a change from Wi-Fi to
   * mobile data; new ones work. */
  async change(): Promise<void> {
    for (const relay of await Promise.all(this.relays.values())) relay.cut = true;
  }

  /** Send the calls of every page in `context` through here. */
  async attach(context: BrowserContext): Promise<void> {
    await context.exposeFunction('__relay', async (ip: string, port: number) => (await this.relay(ip, port)).port);
    await context.addInitScript(() => {
      const relay = (window as unknown as { __relay: (ip: string, port: number) => Promise<number> }).__relay;
      /** null: a candidate that cannot go through a relay. */
      const rewrite = async (line: string): Promise<string | null> => {
        const part = line.split(' ');
        if (part[2]?.toLowerCase() !== 'udp' || !/^\d+(\.\d+){3}$/.test(part[4] ?? '')) return null;
        part[5] = String(await relay(part[4]!, Number(part[5])));
        return part.join(' ');
      };
      const connections: RTCPeerConnection[] = [];
      (window as unknown as { __connections: RTCPeerConnection[] }).__connections = connections;
      const Original = window.RTCPeerConnection;
      window.RTCPeerConnection = class extends Original {
        constructor(config?: RTCConfiguration) {
          super(config);
          connections.push(this);
        }
        override async addIceCandidate(candidate?: RTCIceCandidateInit | null): Promise<void> {
          if (!candidate?.candidate) return super.addIceCandidate(candidate ?? undefined);
          const line = await rewrite(candidate.candidate);
          if (line) await super.addIceCandidate({ ...(candidate instanceof RTCIceCandidate ? candidate.toJSON() : candidate), candidate: line });
        }
        override async setRemoteDescription(description: RTCSessionDescriptionInit): Promise<void> {
          const lines: string[] = [];
          for (const line of (description.sdp ?? '').split('\r\n')) {
            if (!line.startsWith('a=candidate:')) lines.push(line);
            else {
              const changed = await rewrite(line);
              if (changed) lines.push(changed);
            }
          }
          await super.setRemoteDescription({ type: description.type, sdp: lines.join('\r\n') });
        }
      };
    });
  }

  private closed = false;
  async close(): Promise<void> {
    this.closed = true;
    for (const timer of this.timers) clearTimeout(timer);
    for (const relay of await Promise.all(this.relays.values())) relay.socket.close();
  }
}

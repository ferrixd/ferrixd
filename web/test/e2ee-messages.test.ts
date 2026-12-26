import { afterEach, describe, expect, it, vi } from 'vitest';

import { type Bundle, type Directory, Engine, type Letter, SealError } from '../src/e2ee/engine';
import { certify, newAccountKey, readCode, readCredential, encodeCredential, safetyNumber } from '../src/e2ee/identity';
import { MAX_MESSAGES, Mls } from '../src/e2ee/mls';
import { MemoryStore, StoreError, alone } from '../src/e2ee/store';
import { cutText, decodeContent, decodeLetter, encodeContent, encodeLetter, fromTagValue, tagValue } from '../src/e2ee/wire';
import { fromBase64Url, toBase64Url } from '../src/filecrypt';
import { AB, Network, approved, at, device, idOf, say } from './e2ee-network';

const DAY = 86_400_000;
const later = (ms: number) => vi.setSystemTime(Date.now() + ms);
afterEach(() => vi.useRealTimers());

describe('encrypted messages between two people', () => {
  it('are read by the other side and hide the text from the server', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const value = await say(alice, AB, 'geheimes Treffen', ['bob'], { reply: 'm0' });
    expect(value).toMatch(/^1:AAEAA[g-v][A-Za-z0-9_-]{100,}$/);
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true, content: { text: 'geheimes Treffen', reply: 'm0' }, account: 'alice', trust: 'known' });
    // Back from the server on the device that sent it.
    expect(await alice.open(value, at('alice', AB))).toMatchObject({ ok: true, content: { text: 'geheimes Treffen' } });
    const answer = await say(bob, AB, 'ja', ['alice']);
    await alice.receive();
    expect(await alice.open(answer, at('bob', AB))).toMatchObject({ ok: true, content: { text: 'ja' } });
    for (const line of [...net.seen, value]) {
      expect(line).not.toContain('Treffen');
      expect(line).not.toContain(Buffer.from('geheimes Treffen').toString('base64url').slice(4, -4));
    }
  });

  it('reach a device that was away, in any order, once', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const values = [];
    for (let i = 0; i < 5; i++) values.push(await say(alice, AB, `Nachricht ${i}`, ['bob']));
    await bob.receive();
    for (const i of [3, 0, 4, 1, 2]) expect(await bob.open(values[i]!, at('alice', AB, `id${i}`))).toMatchObject({ ok: true, content: { text: `Nachricht ${i}` } });
    // Seen again in the history: from the device's own store.
    expect(await bob.open(values[0]!, at('alice', AB, 'id0'))).toMatchObject({ ok: true });
    // The server passes the same one off as another.
    expect(await bob.open(values[0]!, at('alice', AB, 'id9'))).toEqual({ ok: false, reason: 'replay' });
  });

  it('cannot be moved to another conversation or sender', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const value = await say(alice, AB, 'nur für dich', ['bob']);
    await bob.receive();
    expect(await bob.open(value, at('alice', '#all'))).toEqual({ ok: false, reason: 'foreign' });
    expect(await bob.open(value, { ...at('mallory', AB), id: undefined })).toEqual({ ok: false, reason: 'foreign' });
    const forged = value.slice(0, -1) + (value.endsWith('A') ? 'Q' : 'A');
    expect(await bob.open(forged, at('alice', AB))).toMatchObject({ ok: false });
    expect(await bob.open('2:AAEAAg', at('alice', AB))).toEqual({ ok: false, reason: 'broken' });
  });

  it('can be read where they belong also when they were shown elsewhere first', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const value = await say(alice, AB, 'nur für dich', ['bob']);
    await bob.receive();
    for (const wrong of [at('alice', '#all', 'wrong'), at('mallory', AB, 'wrong'), at('alice', '#all', 'again')]) expect(await bob.open(value, wrong)).toEqual({ ok: false, reason: 'foreign' });
    // Nothing of it is found meanwhile.
    expect(await bob.search(['dich'], {}, 10)).toEqual([]);
    expect(await bob.open(value, at('alice', AB, 'real'))).toMatchObject({ ok: true, content: { text: 'nur für dich' } });
    expect(await bob.search(['dich'], {}, 10)).toMatchObject([{ id: 'real', nick: 'alice' }]);
    // From then on it is that one.
    expect(await bob.open(value, at('alice', AB, 'other'))).toEqual({ ok: false, reason: 'replay' });
    await bob.forget('real');
    expect(await bob.search(['dich'], {}, 10)).toEqual([]);
  });

  it('are not sent to somebody without keys', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    await expect(say(alice, AB, 'x', ['bob'])).rejects.toMatchObject({ reason: 'nobody', account: 'bob' });
    // Nor to somebody whose key packages are not genuine.
    const bob = await device(net, 'bob');
    const [record] = net.of('bob');
    const [other] = net.of('alice');
    record![1].prekeys = [];
    record![1].signed_prekey = other![1].signed_prekey;
    await expect(say(alice, AB, 'x', ['bob'])).rejects.toBeInstanceOf(SealError);
    expect(bob.status).toBe('ready');
  });

  it('go on when a device lost the keys of a group', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const lost = await say(alice, AB, 'eins', ['bob']);
    net.mailbox.clear();
    await bob.receive();
    const result = await bob.open(lost, at('alice', AB));
    if (result.ok || !result.group) throw new Error('should not open');
    expect(result.reason).toBe('unknown');
    await bob.askAgain('alice', result.group);
    await alice.receive();
    const next = await say(alice, AB, 'zwei', ['bob']);
    await bob.receive();
    expect(await bob.open(next, at('alice', AB))).toMatchObject({ ok: true, content: { text: 'zwei' } });
  });
});

describe('several devices', () => {
  it('a new one waits until another approves it with its code', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    await say(alice, AB, 'x', ['bob']);
    await alice.trust('bob', (await alice.safetyNumber('bob'))!.key, true);
    await alice.setEncrypts('#geheim', true);
    const phone = await device(net, 'alice');
    expect(phone.status).toBe('pending');
    await expect(say(phone, AB, 'x', ['bob'])).rejects.toMatchObject({ reason: 'not-ready' });
    // Nothing is encrypted for it yet.
    const before = await say(bob, AB, 'vorher', ['alice']);
    await phone.receive();
    expect(await phone.open(before, at('bob', AB))).toMatchObject({ ok: false, reason: 'unknown' });

    const code = await phone.code();
    expect(code).toMatch(/^([0-9A-Z]{4} ){5}[0-9A-Z]{4}$/);
    const { device: id } = await idOf(phone);
    expect(await alice.approve(id, code.replace(/^./, (c) => (c === 'A' ? 'B' : 'A')))).toBe(false);
    expect(await alice.approve(id, code.toLowerCase().replaceAll(' ', ''))).toBe(true);
    await phone.receive();
    expect(phone.status).toBe('ready');
    // It took over what the other one knew.
    expect(await phone.safetyNumber('bob')).toMatchObject({ verified: true });
    expect(await phone.encrypts('#geheim')).toBe(true);

    const value = await say(bob, AB, 'nachher', ['alice']);
    await phone.receive();
    await alice.receive();
    for (const one of [phone, alice]) expect(await one.open(value, at('bob', AB))).toMatchObject({ ok: true, content: { text: 'nachher' } });
    // What one of them writes, the other one reads as its own.
    const own = await say(phone, AB, 'vom Handy', ['bob']);
    await alice.receive();
    expect(await alice.open(own, at('alice', AB))).toMatchObject({ ok: true, trust: 'verified' });
  });

  it('a code whose secret part is wrong does not let anyone in', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const phone = await device(net, 'alice');
    const { device: id } = await idOf(phone);
    const code = await phone.code();
    const wrong = code.slice(0, -1) + (code.endsWith('A') ? 'B' : 'A');
    for (let i = 0; i < 3; i++) {
      expect(await phone.code()).toBe(code);
      // (The fingerprint is right: only the new device can tell.)
      expect(await alice.approve(id, wrong)).toBe(true);
      await phone.receive();
      expect(phone.status).toBe('pending');
    }
    expect(await phone.code()).not.toBe(code);
  });

  it('a removed one cannot read on', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const phone = await approved(net, 'alice', alice);
    const first = await say(bob, AB, 'eins', ['alice']);
    await phone.receive();
    expect(await phone.open(first, at('bob', AB))).toMatchObject({ ok: true });
    await alice.removeDevice((await idOf(phone)).device);
    const second = await say(bob, AB, 'zwei', ['alice']);
    await phone.receive().catch(() => undefined);
    expect(await phone.open(second, at('bob', AB))).toMatchObject({ ok: false, reason: 'unknown' });
    const again = await device(net, 'alice', {}, phone.store);
    expect(again.status).toBe('removed');
    await again.rejoin();
    expect(again.status).toBe('pending');
  });
});

describe('a channel', () => {
  it('is read by its members until they leave', async () => {
    const net = new Network();
    const [alice, bob, carol] = [await device(net, 'alice'), await device(net, 'bob'), await device(net, 'carol')];
    const one = await say(alice, '#team', 'zu dritt', ['bob', 'carol', 'nokeys']);
    for (const member of [bob, carol]) {
      await member.receive();
      expect(await member.open(one, at('alice', '#team'))).toMatchObject({ ok: true, content: { text: 'zu dritt' } });
    }
    // Carol left or was removed: the others' groups change.
    const two = await say(alice, '#team', 'zu zweit', ['bob', 'nokeys']);
    await carol.receive();
    expect(await carol.open(two, at('alice', '#team'))).toMatchObject({ ok: false, reason: 'unknown' });
    await bob.receive();
    expect(await bob.open(two, at('alice', '#team'))).toMatchObject({ ok: true });
    // Back again, she reads what comes, not what she missed.
    const three = await say(alice, '#team', 'wieder da', ['bob', 'carol']);
    await carol.receive();
    expect(await carol.open(three, at('alice', '#team'))).toMatchObject({ ok: true });
    expect(await carol.open(two, at('alice', '#team'))).toMatchObject({ ok: false });
  });

  it('a member with broken keys does not stop the others', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    await device(net, 'mallory');
    const [record] = net.of('mallory');
    // One flipped bit: the certificate holds, the package's signature not.
    const bad = fromBase64Url(record![1].signed_prekey);
    bad[bad.length - 1]! ^= 1;
    Object.assign(record![1], { prekeys: [], signed_prekey: toBase64Url(bad) });
    const value = await say(alice, '#team', 'geht', ['mallory', 'bob']);
    await bob.receive();
    expect(await bob.open(value, at('alice', '#team'))).toMatchObject({ ok: true });
  });

  describe('a device without usable keys', () => {
    /** `carol` is listed, but nothing she published can be used. */
    const setup = async () => {
      const net = new Network();
      let now = Date.now();
      const alice = await device(net, 'alice', { now: () => now });
      const bob = await device(net, 'bob');
      const carol = await device(net, 'carol');
      const [[name, record]] = net.of('carol') as [[string, Bundle]];
      const good = structuredClone(record);
      Object.assign(record, { prekeys: [], signed_prekey: 'AAAA' });
      await say(alice, '#team', 'eins', ['bob', 'carol']);
      const fetch = vi.spyOn((alice as unknown as { directory: Directory }).directory, 'fetch');
      return { net, alice, bob, carol, fetch, mend: () => net.records.set(name, structuredClone(good)), wait: (ms: number) => (now += ms) };
    };
    const reads = async (who: Awaited<ReturnType<typeof device>>, value: string) => {
      await who.receive();
      return (await who.open(value, at('alice', '#team'))).ok;
    };

    it('is let in once it has new ones, as soon as the server says so', async () => {
      const { alice, bob, carol, mend } = await setup();
      mend();
      alice.published('carol');
      const value = await say(alice, '#team', 'zwei', ['bob', 'carol']);
      expect([await reads(bob, value), await reads(carol, value)]).toEqual([true, true]);
    });

    it('is let in after a while also when nobody says so', async () => {
      const { alice, carol, mend, wait } = await setup();
      mend();
      wait(11 * 60_000);
      expect(await reads(carol, await say(alice, '#team', 'zwei', ['bob', 'carol']))).toBe(true);
    });

    it('costs neither a new group nor a question for each message', async () => {
      const { net, alice, bob, fetch, wait } = await setup();
      const letters = net.mailbox.get(net.of('bob')[0]![0])!.length;
      for (let i = 0; i < 5; i++) await say(alice, '#team', `${i}`, ['bob', 'carol']);
      expect(fetch).not.toHaveBeenCalled();
      wait(11 * 60_000);
      for (let i = 0; i < 5; i++) await say(alice, '#team', `${i}`, ['bob', 'carol']);
      expect(fetch).toHaveBeenCalledTimes(1);
      // What another account publishes is no reason, either.
      alice.published('bob');
      await say(alice, '#team', 'x', ['bob', 'carol']);
      expect(fetch).toHaveBeenCalledTimes(1);
      expect(net.mailbox.get(net.of('bob')[0]![0])!.length).toBe(letters);
      expect(await reads(bob, await say(alice, '#team', 'y', ['bob', 'carol']))).toBe(true);
    });

    it('stops nobody when it cannot be asked for', async () => {
      const { alice, bob, fetch, wait } = await setup();
      wait(11 * 60_000);
      fetch.mockRejectedValueOnce(new Error('no answer'));
      expect(await reads(bob, await say(alice, '#team', 'zwei', ['bob', 'carol']))).toBe(true);
    });
  });

  it('a member cannot speak in another one\'s group', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const carol = await device(net, 'carol');
    await say(alice, '#team', 'x', ['bob', 'carol']);
    await bob.receive();
    await carol.receive();
    const [[, state]] = (await bob.store.list<Uint8Array>('s/')) as [[string, Uint8Array]];
    const { message } = await bob.mls.seal(state, encodeContent({ to: '#team', text: 'ich bin alice' }));
    expect(await carol.open(tagValue(message), at('alice', '#team'))).toEqual({ ok: false, reason: 'broken' });
  });
});

describe('changed keys', () => {
  it('stop a direct message until the user accepts them', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    await say(alice, AB, 'x', ['bob']);
    const before = await alice.safetyNumber('bob');
    expect(before!.number).toBe((await bob.safetyNumber('alice'))!.number);
    expect(before!.number).toMatch(/^(\d{5} ){11}\d{5}$/);

    // The server puts its own key in the place of bob's.
    const evil = new Network();
    await device(evil, 'bob');
    const real = new Map(net.records);
    for (const [name] of net.of('bob')) net.records.delete(name);
    for (const [name, b] of evil.records) net.records.set(name, b);
    await expect(say(alice, AB, 'geheim', ['bob'])).rejects.toMatchObject({ reason: 'changed', account: 'bob' });
    expect(await alice.readers(['bob'])).toEqual([{ account: 'bob', trust: 'changed', devices: 1 }]);
    expect(await alice.safetyNumber('bob')).toMatchObject({ changed: true, verified: false });
    expect((await alice.safetyNumber('bob'))!.number).not.toBe(before!.number);

    // Or adds a device next to the real ones.
    for (const [name, b] of real) net.records.set(name, b);
    await expect(say(alice, AB, 'geheim', ['bob'])).rejects.toMatchObject({ reason: 'changed' });
    expect(await alice.safetyNumber('bob')).toBeNull();
    for (const [name] of evil.records) net.records.delete(name);
    await say(alice, AB, 'wieder gut', ['bob']);

    // Bob really starts over; alice compares and accepts.
    await bob.reset();
    await expect(say(alice, AB, 'x', ['bob'])).rejects.toMatchObject({ reason: 'changed' });
    const fresh = (await alice.safetyNumber('bob'))!;
    expect(fresh.number).toBe((await bob.safetyNumber('alice'))!.number);
    await alice.trust('bob', fresh.key, true);
    const value = await say(alice, AB, 'neu', ['bob']);
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true });
  });

  it('are shown on what somebody with another key wrote, and keep them out of a channel', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const first = await say(bob, '#team', 'x', ['alice']);
    await alice.receive();
    expect(await alice.open(first, at('bob', '#team'))).toMatchObject({ ok: true, trust: 'known' });
    await bob.reset();
    const second = await say(bob, '#team', 'neu', ['alice']);
    await alice.receive();
    expect(await alice.open(second, at('bob', '#team'))).toMatchObject({ ok: true, trust: 'changed' });
    const value = await say(alice, '#team', 'nicht für bob', ['bob']);
    await bob.receive();
    expect(await bob.open(value, at('alice', '#team'))).toMatchObject({ ok: false, reason: 'unknown' });
  });
});

describe('stolen keys', () => {
  it('do not open what was read before (forward secrecy)', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const value = await say(alice, AB, 'schon gelesen', ['bob']);
    const [letter] = [...net.mailbox.values()].flat();
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true });
    for (const victim of [alice, bob]) {
      const thief = victim.store.copy();
      // The text itself is on the device; the keys are to be of no use.
      await thief.write((await thief.list('m/')).map(([key]) => [key, undefined]));
      const stolen = await device(net, victim === alice ? 'alice' : 'bob', {}, thief);
      net.mailbox.set(`bob/${(await idOf(bob)).device}`, [letter!]);
      await stolen.receive();
      expect(await stolen.open(value, at('alice', AB))).toMatchObject({ ok: false });
    }
  });

  it('do not open what is written after the next change of keys (recovery)', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const first = await say(alice, AB, 'x', ['bob']);
    await bob.receive();
    const thief = bob.store.copy();
    const spy = async (value: string) => {
      const eve = new Engine(bob.mls, thief, { ...net.directory('bob'), acknowledge: () => Promise.resolve(), publish: () => Promise.resolve(), addPrekeys: () => Promise.resolve() }, { account: 'bob' });
      eve.status = 'ready';
      await eve.receive();
      return eve.open(value, at('alice', AB));
    };
    // The theft is real: it opens what comes next.
    expect(await spy(first)).toMatchObject({ ok: true });
    // A day later both devices have replaced their keys.
    later(DAY + 1000);
    await bob.tend();
    const value = await say(alice, AB, 'wieder geheim', ['bob']);
    expect(await spy(value)).toMatchObject({ ok: false });
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true });
  });

  it('groups end after a number of messages', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const values = [];
    for (let i = 0; i <= MAX_MESSAGES; i++) values.push(await say(alice, AB, String(i), ['bob']));
    expect(new Set(values.map((v) => alice.mls.groupOf(fromTagValue(v)!))).size).toBe(2);
    await bob.receive();
    // Even when the last one arrives first.
    for (const v of values.reverse()) expect(await bob.open(v, at('alice', AB))).toMatchObject({ ok: true });
  }, 60_000);
});

describe('keys of a device', () => {
  it('are used once while there are any, and replaced', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const [[, record]] = net.of('bob') as [[string, Bundle]];
    expect(record.prekeys).toHaveLength(20);
    const secrets = async () => (await bob.store.list('kp/')).length;
    const before = await secrets();
    await say(alice, AB, 'x', ['bob']);
    await bob.receive();
    expect(await secrets()).toBe(before - 1);
    record.prekeys.splice(0);
    await bob.tend();
    expect(net.of('bob')[0]![1].prekeys).toHaveLength(20);
  });

  it('open a handshake that waited while they were replaced, then go', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    later(29 * DAY);
    const value = await say(alice, AB, 'spät', ['bob']);
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true });
    later(4 * DAY);
    await bob.tend();
    later(4 * DAY);
    await bob.tend();
    // This batch and the one before; not the first.
    expect((await bob.store.list('kp/')).length).toBeLessThanOrEqual(42);
  });
});

describe('what is kept on the device', () => {
  it('can be searched and forgotten', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    const value = await say(alice, AB, 'Der Schlüssel liegt unter der Matte', ['bob']);
    await bob.receive();
    await bob.open(value, at('alice', AB, 'gone'));
    expect(await bob.search(['matte', 'SCHLÜSSEL'], {}, 10)).toMatchObject([{ id: 'gone', content: { to: AB } }]);
    expect(await bob.search(['matte'], { to: ['#team'] }, 10)).toEqual([]);
    expect(await bob.search(['matte'], { to: ['#team', AB] }, 10)).toHaveLength(1);
    expect(await bob.search(['matte'], { to: [] }, 10)).toEqual([]);
    await bob.forget('gone');
    expect(await bob.search(['matte'], {}, 10)).toEqual([]);
  });
});

describe('the wire format', () => {
  it('hides the exact length and reads back', () => {
    const short = encodeContent({ to: '#a', text: 'ja' });
    expect(short.length).toBe(encodeContent({ to: '#a', text: 'nein, auf keinen Fall' }).length);
    expect(decodeContent(short)).toEqual({ to: '#a', text: 'ja' });
    expect(decodeContent(new TextEncoder().encode('{"to":"#a","text":5}'))).toBeNull();
    expect(decodeContent(new Uint8Array([0xff]))).toBeNull();
    const letter = encodeLetter(new Uint8Array([1, 2, 3]), new Uint8Array([4]));
    expect(decodeLetter(letter)).toEqual({ welcome: new Uint8Array([1, 2, 3]), message: new Uint8Array([4]) });
    expect(decodeLetter(toBase64Url(new Uint8Array([1, 0, 0, 0, 9, 1])))).toBeNull();
  });

  it('cuts long texts without losing anything', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    for (const text of ['wort '.repeat(3000), '🦀'.repeat(3000), '"\\\n'.repeat(3000), 'x'.repeat(9000)]) {
      const pieces = cutText(text);
      expect(pieces.join('')).toBe(text);
      for (const p of pieces.slice(0, 2)) await say(alice, `#${'k'.repeat(63)}`, p, [], { reply: 'r'.repeat(64) });
    }
    expect(cutText('')).toEqual(['']);
  });

  it('certificates hold for one account, device and key', () => {
    const key = newAccountKey();
    const pub = fromBase64Url(newAccountKey().pub);
    const cert = certify(key, 'alice', 'web-1', pub);
    const good = { account: 'alice', device: 'web-1', key: key.pub, cert };
    expect(readCredential(encodeCredential(good), pub)).toEqual(good);
    for (const bad of [{ account: 'bob' }, { device: 'web-2' }, { key: newAccountKey().pub }, { cert: 'AAAA' }, { pending: true as const }]) expect(readCredential(encodeCredential({ ...good, ...bad }), pub)).toBeNull();
    expect(readCredential(encodeCredential(good), fromBase64Url(newAccountKey().pub))).toBeNull();
    expect(readCode('abcd-efgh iloU')).toBe('ABCD EFGH 110V');
  });

  it('the safety number does not depend on who asks', async () => {
    const a = { account: 'alice', key: newAccountKey().pub };
    const b = { account: 'bob', key: newAccountKey().pub };
    expect(await safetyNumber(a, b)).toBe(await safetyNumber(b, a));
    expect(await safetyNumber(a, b)).not.toBe(await safetyNumber(a, { ...b, account: 'carol' }));
  });
});

/** A store that can refuse to write. */
class ShakyStore extends MemoryStore {
  full = false;
  /** How many more changes still work. */
  left = Infinity;
  override write(changes: Parameters<MemoryStore['write']>[0]): Promise<void> {
    return this.full || this.left-- <= 0 ? Promise.reject(new StoreError('full')) : super.write(changes);
  }
}

describe('when something fails', () => {
  afterEach(() => vi.restoreAllMocks());

  it('a handshake that could not be stored is fetched again', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const store = new ShakyStore();
    const bob = await device(net, 'bob', {}, store);
    const value = await say(alice, AB, 'halt fest', ['bob']);
    store.full = true;
    await expect(bob.receive()).rejects.toBeInstanceOf(StoreError);
    store.full = false;
    await bob.receive();
    expect(await bob.open(value, at('alice', AB))).toMatchObject({ ok: true });
  });

  it('so is an approval', async () => {
    const net = new Network();
    const first = await device(net, 'alice');
    const store = new ShakyStore();
    const second = await device(net, 'alice', {}, store);
    expect(await first.approve((await idOf(second)).device, await second.code())).toBe(true);
    store.full = true;
    await expect(second.receive()).rejects.toBeInstanceOf(StoreError);
    store.full = false;
    await second.receive();
    expect(second.status).toBe('ready');
  });

  it('an approval is all there or not at all, wherever the store fails', async () => {
    // Fails at the first change, the second one, … until none is left.
    let steps = 0;
    for (let failed = true; failed; steps++) {
      const net = new Network();
      const first = await device(net, 'alice');
      await device(net, 'bob');
      const { key } = (await first.safetyNumber('bob'))!;
      await first.trust('bob', key, true);
      const store = new ShakyStore();
      const second = await device(net, 'alice', {}, store);
      const { device: id } = await idOf(second);
      await first.approve(id, await second.code());
      store.left = steps;
      failed = await second.receive().then(() => false, (err: unknown) => {
        expect(err).toBeInstanceOf(StoreError);
        return true;
      });
      store.left = Infinity;
      await second.receive();
      expect(second.status, `after ${steps} changes`).toBe('ready');
      expect(net.of('alice').find(([name]) => name.endsWith(id))![1].identity_key).toBe((await idOf(first)).key.pub);
      expect(await second.pinned('bob')).toMatchObject({ key, verified: true });
      expect(net.mailbox.get(`alice/${id}`) ?? []).toEqual([]);
    }
    expect(steps).toBeGreaterThan(2);
  });

  it('an approved device that could not publish its keys does so later', async () => {
    const net = new Network();
    const first = await device(net, 'alice');
    const second = await device(net, 'alice');
    await first.approve((await idOf(second)).device, await second.code());
    const directory = (second as unknown as { directory: { publish: () => Promise<void> } }).directory;
    vi.spyOn(directory, 'publish').mockRejectedValueOnce(new Error('no answer'));
    await expect(second.receive()).rejects.toThrow('no answer');
    expect(second.status).toBe('pending');
    await second.receive();
    expect(second.status).toBe('ready');
    const bob = await device(net, 'bob');
    await say(bob, AB, 'an beide', ['alice']);
    expect((await second.ownDevices()).map((d) => d.state).sort()).toEqual(['approved', 'this']);
  });

  it.each([['one-time keys', true], ['no one-time keys left', false]])('one that comes again changes nothing (%s)', async (_, spare) => {
    // A linked server that did not hear of the acknowledgement brings it
    // again, whatever has happened since.
    const net = new Network();
    const kept = new Map<string, Letter[]>();
    const directory = net.directory.bind(net);
    net.directory = (account) => {
      const own = directory(account);
      return {
        ...own,
        // (The last package is given out more than once.)
        fetch: async (of, id) => {
          const bundle = await own.fetch(of, id);
          return bundle && (spare ? bundle : { ...bundle, prekeys: [] });
        },
        send: async (to, data) => {
          await own.send(to, data);
          for (const name of to) kept.set(name, [...(kept.get(name) ?? []), net.mailbox.get(name)!.at(-1)!]);
        },
      };
    };
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    await alice.trust('bob', (await alice.safetyNumber('bob'))!.key, true);
    const phone = await approved(net, 'alice', alice);
    const { device: id } = await idOf(phone);
    const everyone = [[phone, `alice/${id}`], [alice, `alice/${(await idOf(alice)).device}`], [bob, `bob/${(await idOf(bob)).device}`]] as const;
    const receive = async () => {
      for (const [engine] of everyone) await engine.receive();
    };
    for (const name of ['old name', 'new name']) {
      await alice.rename(id, name);
      await receive();
    }
    await alice.setEncrypts(AB, true);
    await receive();
    await phone.setEncrypts(AB, false);
    const first = await say(bob, AB, 'one', ['alice']);
    await receive();
    expect(await phone.open(first, at('bob', AB, 'first'))).toMatchObject({ ok: true });
    const group = [...(await phone.store.list<{ account: string }>('g/'))].find(([, meta]) => meta.account === 'bob')![0].slice(2);
    await phone.askAgain('bob', group);
    await receive();
    const second = await say(bob, AB, 'two', ['alice']);
    await receive();
    expect(await phone.open(second, at('bob', AB, 'second'))).toMatchObject({ ok: true });

    // (The supply of one-time keys is not what a letter says.)
    const state = async (engine: Engine) => JSON.stringify((await engine.store.list('')).filter(([key]) => !key.startsWith('kp')).sort(([a], [b]) => (a < b ? -1 : 1)), (_key, value: unknown) => (value instanceof Uint8Array ? toBase64Url(value) : value));
    let replayed = 0;
    for (const [engine, name] of everyone) {
      for (const letter of kept.get(name) ?? []) {
        const before = await state(engine);
        net.mailbox.set(name, [letter]);
        await engine.receive();
        expect(await state(engine), `letter ${letter.id} to ${name}`).toBe(before);
        expect(net.mailbox.get(name)).toEqual([]);
        replayed++;
      }
    }
    expect(replayed).toBeGreaterThan(6);
    expect((await alice.ownDevices()).find((d) => d.device === id)?.name).toBe('new name');
    const third = await say(bob, AB, 'three', ['alice']);
    await receive();
    expect(await phone.open(third, at('bob', AB, 'third'))).toMatchObject({ ok: true, content: { text: 'three' } });
  });

  it('one that cannot be read does not come again', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const net = new Network();
    const alice = await device(net, 'alice');
    const bob = await device(net, 'bob');
    await say(alice, AB, 'x', ['bob']);
    const [[name, [letter]]] = [...net.mailbox] as unknown as [[string, [{ data: string }]]];
    const read = decodeLetter(letter.data)!;
    read.welcome[read.welcome.length - 1]! ^= 1;
    letter.data = encodeLetter(read.welcome);
    await bob.receive();
    expect(net.mailbox.get(name)).toEqual([]);
  });

  it('joined groups are told of, also when looking after the keys fails', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const net = new Network();
    const alice = await device(net, 'alice');
    const joined = vi.fn();
    const bob = await device(net, 'bob', { joined });
    await say(alice, AB, 'x', ['bob']);
    later(2 * DAY);
    const directory = (bob as unknown as { directory: { publish: () => Promise<void> } }).directory;
    vi.spyOn(directory, 'publish').mockRejectedValue(new Error('no answer'));
    await expect(bob.receive()).rejects.toThrow('no answer');
    expect(joined).toHaveBeenCalledTimes(1);
  });

  it('an approval that reaches no device says so', async () => {
    const net = new Network();
    const first = await device(net, 'alice');
    const second = await device(net, 'alice');
    const id = (await idOf(second)).device;
    const [, record] = net.of('alice').find(([name]) => name.endsWith(id))!;
    const bad = fromBase64Url(record.signed_prekey);
    bad[bad.length - 1]! ^= 1;
    Object.assign(record, { prekeys: [], signed_prekey: toBase64Url(bad) });
    await expect(first.approve(id, await second.code())).rejects.toBeInstanceOf(SealError);
  });

  it('a new handshake is asked for again later', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const net = new Network();
    await device(net, 'alice');
    const bob = await device(net, 'bob');
    const directory = (bob as unknown as { directory: { send: () => Promise<void> } }).directory;
    const send = vi.spyOn(directory, 'send').mockRejectedValueOnce(new Error('no answer'));
    await expect(bob.askAgain('alice', 'G')).rejects.toThrow('no answer');
    await bob.askAgain('alice', 'G');
    expect(send).toHaveBeenCalledTimes(1);
    later(61_000);
    await bob.askAgain('alice', 'G');
    later(61_000);
    await bob.askAgain('alice', 'G');
    expect(send).toHaveBeenCalledTimes(2);
  });

  it('a logout deletes the keys here without waiting for the server', async () => {
    const net = new Network();
    const alice = await device(net, 'alice');
    const directory = (alice as unknown as { directory: { remove: () => Promise<void> } }).directory;
    vi.spyOn(directory, 'remove').mockReturnValue(new Promise(() => undefined));
    void alice.leave();
    await vi.waitFor(async () => expect(await alice.store.list('')).toEqual([]), { timeout: 1000 });
  });

  it('nothing is left unhandled when the page ends in the middle', async () => {
    // A browser that lets go of the lock without passing the failure on.
    vi.stubGlobal('navigator', { locks: { request: (_name: string, task: () => Promise<unknown>) => (void task(), new Promise(() => undefined)) } });
    const unhandled = vi.fn();
    process.on('unhandledRejection', unhandled);
    try {
      void alone('x', () => Promise.reject(new Error('Not connected')));
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(unhandled).not.toHaveBeenCalled();
    } finally {
      process.off('unhandledRejection', unhandled);
      vi.unstubAllGlobals();
    }
  });

  it('a task that fails says so, and lets the next one in', async () => {
    await expect(alone('y', () => Promise.reject(new Error('no')))).rejects.toThrow('no');
    await expect(alone('y', () => Promise.resolve(1))).resolves.toBe(1);
  });
});

describe('a browser that cannot make every signature key', () => {
  const failing = (times: number) => {
    const make = crypto.subtle.generateKey.bind(crypto.subtle) as (...args: unknown[]) => Promise<unknown>;
    let left = times;
    return vi.spyOn(crypto.subtle, 'generateKey').mockImplementation(((...args: unknown[]) => (left-- > 0 ? Promise.reject(new DOMException('failed', 'OperationError')) : make(...args))) as never);
  };
  afterEach(() => vi.restoreAllMocks());

  it('tries again, as WebKit with libgcrypt makes the next one', async () => {
    failing(2);
    const mls = await Mls.load();
    vi.restoreAllMocks();
    failing(4);
    expect((await mls.deviceKey()).publicKey).toHaveLength(32);
  });

  it('gives up if it makes none at all', async () => {
    const make = failing(Infinity);
    await expect(Mls.load()).rejects.toThrow('Signature key generation failed');
    expect(make).toHaveBeenCalledTimes(5);
  });
});

/** The key directory over IRC: what is asked, and how answers are read. */

import { describe, expect, test, vi } from 'vitest';

import { KeysRefused, ServerDirectory } from '../src/e2ee/directory';
import type { Message } from '../src/irc/message';
import { toBase64Url } from '../src/filecrypt';
import { fakeChat } from './helpers';

const encoded = (value: string) => toBase64Url(new TextEncoder().encode(value));

function setup(answer: (msg: Message, data: string) => string[] | undefined = () => undefined) {
  const fake = fakeChat('me');
  const raw = fake.chat.client as unknown as { outTokens: number; ws: { send(s: string): void } };
  let data = '';
  const lines: string[] = [];
  raw.ws.send = (line) => {
    raw.outTokens = 10;
    // (Only tags and words: what these commands are made of.)
    const [, tag = '', rest = ''] = /^(?:@(\S+) )?(.*?)\r?\n?$/.exec(line) ?? [];
    const [command = '', ...params] = rest.split(' ');
    lines.push(rest);
    if (rest === 'KEYS DATA') data = tag.split('+ferrix.chat/data=')[1] ? data + tag.split('+ferrix.chat/data=')[1]! : '';
    const got = answer({ command, params, tags: {}, source: null } as unknown as Message, data);
    if (got) queueMicrotask(() => fake.feed(...got));
  };
  const events = { changed: vi.fn(), mail: vi.fn() };
  const wait = vi.fn(() => Promise.resolve());
  return { ...fake, directory: new ServerDirectory(fake.chat.client, events, wait), events, wait, lines };
}

describe('the key directory', () => {
  test('asks for devices once, until the server reports a change', async () => {
    const { directory, lines, feed, events } = setup(({ params }) => params.slice(1).flatMap((a) => [...(a === 'bob' ? [':srv KEYS DEVICE bob phone K1', ':srv KEYS DEVICE bob laptop K2'] : []), `:srv KEYS ENDDEVICES ${a}`]));
    const both = await Promise.all([directory.devices(['bob', 'carol']), directory.devices(['bob'])]);
    expect(both[0]).toEqual(new Map([['bob', [{ device: 'phone', key: 'K1' }, { device: 'laptop', key: 'K2' }]], ['carol', []]]));
    expect(both[1]!.get('bob')).toHaveLength(2);
    expect(lines).toEqual(['KEYS DEVICES bob carol']);
    feed(':srv KEYS CHANGED Bob');
    expect(events.changed).toHaveBeenCalledWith('bob');
    await directory.devices(['bob', 'carol']);
    expect(lines).toEqual(['KEYS DEVICES bob carol', 'KEYS DEVICES bob']);
  });

  test('puts a bundle together from its pieces, and waits when told to', async () => {
    const bundle = { identity_key: 'K', signed_prekey: 'S'.repeat(5000), signature: 'X', prekeys: ['one'] };
    const text = encoded(JSON.stringify(bundle));
    let refused = false;
    const { directory, wait } = setup(({ params: [, account, device] }) => {
      if (device === 'gone') return [`:srv FAIL KEYS NO_SUCH_DEVICE FETCH ${account} ${device} :No such device`];
      if (!refused) {
        refused = true;
        return [`:srv FAIL KEYS RATE_LIMITED FETCH ${account} ${device} :Slow down`];
      }
      return [`@ferrix.chat/data=${text.slice(0, 4000)} :srv KEYS BUNDLE bob phone 1/2`, `@ferrix.chat/data=${text.slice(4000)} :srv KEYS BUNDLE bob phone 2/2`];
    });
    expect(await directory.fetch('bob', 'phone')).toEqual(bundle);
    expect(wait).toHaveBeenCalledTimes(1);
    expect(await directory.fetch('bob', 'gone')).toBeNull();
  });

  test('uploads one thing after the other, in pieces', async () => {
    const got: string[] = [];
    const { directory, lines } = setup(({ params }, data) => {
      if (params[0] === 'SEND') return (got.push(data), [':srv KEYS SENT']);
      if (params[0] === 'PREKEYS') return (got.push(data), [`:srv KEYS PUBLISHED ${params[1]} 1`]);
      return undefined;
    });
    const letter = 'L'.repeat(9000);
    await Promise.all([directory.send(['bob/phone', 'bob/laptop'], letter), directory.addPrekeys('mine', ['a', 'b'])]);
    expect(got).toEqual([letter, encoded('a b')]);
    expect(lines).toEqual(['KEYS DATA', 'KEYS DATA', 'KEYS DATA', 'KEYS DATA', 'KEYS TO :bob/phone bob/laptop', 'KEYS SEND', 'KEYS DATA', 'KEYS DATA', 'KEYS PREKEYS mine @']);
  });

  test('reads the mailbox, and says what is refused', async () => {
    const { directory, events, feed } = setup(({ params }) =>
      params[0] === 'MAIL'
        ? ['@ferrix.chat/data=ab :srv KEYS LETTER phone 1 Bob 1/2', '@ferrix.chat/data=cd :srv KEYS LETTER phone 1 Bob 2/2', '@ferrix.chat/data=ef :srv KEYS LETTER phone 2 carol 1/1', ':srv KEYS ENDMAIL phone + 7']
        : params[0] === 'REMOVE'
          ? [':srv FAIL KEYS ACCOUNT_REQUIRED REMOVE :Log in first']
          : params[0] === 'SEND'
            ? [':srv FAIL KEYS TOO_MANY_RECIPIENTS SEND :Too many']
            : undefined,
    );
    feed(':srv KEYS WAITING phone');
    expect(events.mail).toHaveBeenCalledWith('phone');
    expect(await directory.mail('phone')).toEqual({ letters: [{ id: '1', sender: 'bob', data: 'abcd' }, { id: '2', sender: 'carol', data: 'ef' }], more: true, prekeys: 7 });
    await expect(directory.remove('phone')).rejects.toMatchObject({ code: 'ACCOUNT_REQUIRED' });
    await expect(directory.send(['bob/phone'], 'x')).rejects.toMatchObject({ code: 'TOO_MANY_RECIPIENTS' });
  });

  test('a late answer is not taken for the next one', async () => {
    vi.useFakeTimers();
    try {
      const { directory, feed } = setup();
      const first = directory.send(['bob/phone'], 'one');
      const failed = expect(first).rejects.toMatchObject({ code: 'TIMEOUT' });
      await vi.advanceTimersByTimeAsync(31_000);
      await failed;
      let sent = false;
      void directory.send(['bob/phone'], 'two').then(() => (sent = true));
      await vi.advanceTimersByTimeAsync(1000);
      feed(':srv KEYS SENT 1 1');
      await vi.advanceTimersByTimeAsync(0);
      expect(sent).toBe(false);
      feed(':srv KEYS SENT 2 1');
      await vi.advanceTimersByTimeAsync(0);
      expect(sent).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  test('an open question ends with the directory', async () => {
    const { directory } = setup();
    const asked = directory.mail('phone');
    directory.dispose();
    await expect(asked).rejects.toBeInstanceOf(KeysRefused);
  });
});

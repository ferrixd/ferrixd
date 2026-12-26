/** The key directory over IRC: what is asked, and how answers are read. */

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';

import { KeysRefused, ServerDirectory } from '../src/e2ee/directory';
import type { Message } from '../src/irc/message';
import { toBase64Url } from '../src/filecrypt';
import { fakeChat } from './helpers';

const encoded = (value: string) => toBase64Url(new TextEncoder().encode(value));

function setup(answer: (msg: Message, data: string) => string[] | undefined = () => undefined) {
  const fake = fakeChat('me');
  const raw = fake.chat.client as unknown as { outTokens: number; caps: Set<string>; ws: { send(s: string): void } };
  raw.caps.add('labeled-response');
  /** The labels of the lines that have one. */
  const labels: string[] = [];
  /** What the send bucket gets back for each line. */
  const bucket = { tokens: 10 };
  let data = '';
  const lines: string[] = [];
  raw.ws.send = (line) => {
    raw.outTokens = bucket.tokens;
    // (Only tags and words: what these commands are made of.)
    const [, tag = '', rest = ''] = /^(?:@(\S+) )?(.*?)\r?\n?$/.exec(line) ?? [];
    const [command = '', ...params] = rest.split(' ');
    lines.push(rest);
    const label = /(?:^|;)label=([^;]+)/.exec(tag)?.[1];
    if (label) labels.push(label);
    if (rest === 'KEYS DATA') data = tag.split('+ferrix.chat/data=')[1] ? data + tag.split('+ferrix.chat/data=')[1]! : '';
    const got = answer({ command, params, tags: {}, source: null } as unknown as Message, data);
    // (One line answers one with a label.)
    if (got) queueMicrotask(() => fake.feed(...got.map((l) => (label ? `@label=${label} ${l}` : l))));
  };
  const events = { changed: vi.fn(), mail: vi.fn() };
  const wait = vi.fn(() => Promise.resolve());
  return { ...fake, directory: new ServerDirectory(fake.chat.client, events, wait), events, wait, lines, labels, bucket };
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

  describe('when answers are late', () => {
    beforeEach(() => void vi.useFakeTimers());
    afterEach(() => void vi.useRealTimers());

    test('one to an upload is never taken for the next one\'s, however late', async () => {
      for (const late of [1000, 119_000, 3_600_000]) {
        const { directory, feed, labels } = setup();
        const failed = expect(directory.send(['bob/phone'], 'one')).rejects.toMatchObject({ code: 'TIMEOUT' });
        await vi.advanceTimersByTimeAsync(31_000);
        await failed;
        await vi.advanceTimersByTimeAsync(late);
        let sent = false;
        void directory.send(['bob/phone'], 'two').then(() => (sent = true));
        await vi.advanceTimersByTimeAsync(1000);
        feed(`@label=${labels[0]} :srv KEYS SENT 1 1`);
        await vi.advanceTimersByTimeAsync(0);
        expect(sent, `${late} ms`).toBe(false);
        feed(`@label=${labels[1]} :srv KEYS SENT 2 1`);
        await vi.advanceTimersByTimeAsync(0);
        expect(sent, `${late} ms`).toBe(true);
      }
    });

    test('a refusal that comes late does not end the next upload', async () => {
      const { directory, feed, labels } = setup();
      const failed = expect(directory.addPrekeys('mine', ['a'])).rejects.toMatchObject({ code: 'TIMEOUT' });
      await vi.advanceTimersByTimeAsync(31_000);
      await failed;
      const next = directory.addPrekeys('mine', ['b']);
      await vi.advanceTimersByTimeAsync(0);
      feed(`@label=${labels[0]} :srv FAIL KEYS TOO_MANY_PREKEYS PREKEYS mine :Too many`, `@label=${labels[1]} :srv KEYS PUBLISHED mine 1`);
      await expect(next).resolves.toBeUndefined();
    });

    test('the wait starts when the question goes out, not in the queue before', async () => {
      const { directory, chat, lines, bucket, feed, labels } = setup();
      // Many lines ahead of it, which go out slowly.
      bucket.tokens = 0;
      for (let i = 0; i < 300; i++) chat.client.send('PING', [String(i)]);
      const settled = vi.fn();
      const sent = directory.send(['bob/phone'], 'one').finally(settled);
      const asked = directory.remove('mine').finally(settled);
      await vi.advanceTimersByTimeAsync(40_000);
      expect(lines.filter((l) => l.startsWith('KEYS'))).toEqual([]);
      expect(settled).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(20_000);
      expect(lines).toEqual(expect.arrayContaining(['KEYS SEND', 'KEYS REMOVE mine']));
      feed(`@label=${labels[0]} :srv KEYS SENT 1 1`, ':srv KEYS REMOVED mine');
      await Promise.all([sent, asked]);
    });

    test('a list or a letter that is late does not end up in the next answer', async () => {
      const { directory, feed } = setup();
      const failed = expect(directory.mail('phone')).rejects.toMatchObject({ code: 'TIMEOUT' });
      feed('@ferrix.chat/data=ab :srv KEYS LETTER phone 1 bob 1/2');
      await vi.advanceTimersByTimeAsync(31_000);
      await failed;
      const next = directory.mail('phone');
      feed('@ferrix.chat/data=cd :srv KEYS LETTER phone 1 bob 2/2', ':srv KEYS ENDMAIL phone . 7');
      feed('@ferrix.chat/data=abcd :srv KEYS LETTER phone 1 bob 1/1', ':srv KEYS ENDMAIL phone . 7');
      expect((await next).letters).toEqual([{ id: '1', sender: 'bob', data: 'abcd' }]);
    });

    test('nor one that comes slowly, piece by piece', async () => {
      const { directory, feed } = setup();
      const slow = directory.mail('phone').catch((err: unknown) => err);
      for (let i = 1; i < 8; i++) {
        feed(`@ferrix.chat/data=x${i} :srv KEYS LETTER phone 1 bob ${i}/8`);
        await vi.advanceTimersByTimeAsync(i < 4 ? 25_000 : 100_000);
      }
      // (It counts as failed after a pause that is too long.)
      expect(await slow).toMatchObject({ code: 'TIMEOUT' });
      const next = directory.mail('phone');
      feed('@ferrix.chat/data=x8 :srv KEYS LETTER phone 1 bob 8/8', ':srv KEYS ENDMAIL phone . 7');
      feed('@ferrix.chat/data=abcd :srv KEYS LETTER phone 1 bob 1/1', ':srv KEYS ENDMAIL phone . 7');
      expect((await next).letters).toEqual([{ id: '1', sender: 'bob', data: 'abcd' }]);
    });

    test('an answer that keeps coming is waited for', async () => {
      const { directory, feed } = setup();
      const mail = directory.mail('phone');
      for (let i = 1; i <= 4; i++) {
        await vi.advanceTimersByTimeAsync(20_000);
        feed(`@ferrix.chat/data=x${i} :srv KEYS LETTER phone 1 bob ${i}/4`);
      }
      feed(':srv KEYS ENDMAIL phone . 7');
      expect((await mail).letters).toEqual([{ id: '1', sender: 'bob', data: 'x1x2x3x4' }]);
    });
  });

  test('an upload with a bad piece fails with the reason, and once', async () => {
    let bad = true;
    const { directory } = setup(({ params }, data) => {
      if (params[0] === 'DATA' && data && bad) return [':srv FAIL KEYS INVALID_DATA DATA :Not base64url'];
      if (params[0] !== 'SEND') return undefined;
      if (!bad) return [':srv KEYS SENT 2 1'];
      bad = false;
      return [':srv FAIL KEYS NOTHING_TO_SEND SEND :Upload first'];
    });
    const [first, second] = await Promise.allSettled([directory.send(['bob/phone'], 'one'), directory.send(['bob/phone'], 'two')]);
    expect(first).toMatchObject({ status: 'rejected', reason: { code: 'INVALID_DATA' } });
    expect(second.status).toBe('fulfilled');
  });

  test('not all of the recipients is not all right', async () => {
    const { directory } = setup(({ params }) =>
      params[0] === 'TO' ? [':srv FAIL KEYS TOO_MANY_RECIPIENTS TO :Too many'] : params[0] === 'SEND' ? [':srv KEYS SENT 1 200'] : undefined,
    );
    await expect(directory.send(['bob/phone'], 'x')).rejects.toMatchObject({ code: 'TOO_MANY_RECIPIENTS' });
  });

  test('an upload waits and tries again when it is too much', async () => {
    let left = 3;
    const { directory, wait } = setup(({ params }) => (params[0] === 'SEND' ? [left-- > 0 ? ':srv FAIL KEYS RATE_LIMITED SEND :Slow down' : ':srv KEYS SENT 1 1'] : undefined));
    await directory.send(['bob/phone'], 'x');
    expect(wait).toHaveBeenCalledTimes(3);
  });

  test('a lost connection ends an upload at once, and the next one goes on', async () => {
    let quiet = true;
    const { directory, chat, lines } = setup(({ params }) => (params[0] === 'SEND' && !quiet ? [':srv KEYS SENT 1 1'] : undefined));
    const first = directory.send(['bob/phone'], 'one');
    const failed = expect(first).rejects.toMatchObject({ code: 'CLOSED' });
    await vi.waitFor(() => expect(lines).toContain('KEYS SEND'));
    for (const fn of (chat.client as unknown as { closeListeners: Iterable<() => void> }).closeListeners) fn();
    await failed;
    quiet = false;
    await expect(directory.send(['bob/phone'], 'two')).resolves.toBeUndefined();
  });

  test('what waits to be sent ends with the directory, and is not sent for whoever comes next', async () => {
    const { directory, wait, lines } = setup(({ params }) => (params[0] === 'SEND' ? [':srv FAIL KEYS RATE_LIMITED SEND :Slow down'] : undefined));
    let go = () => {};
    wait.mockImplementation(() => new Promise<void>((resolve) => (go = resolve)));
    const uploads = [directory.send(['bob/phone'], 'one'), directory.send(['bob/phone'], 'two'), directory.addPrekeys('mine', ['a'])];
    const ended = uploads.map((upload) => expect(upload).rejects.toMatchObject({ code: 'CLOSED' }));
    await vi.waitFor(() => expect(wait).toHaveBeenCalledOnce());
    const before = lines.length;
    directory.dispose();
    go();
    await Promise.all(ended);
    expect(lines).toHaveLength(before);
  });

  test('an open question ends with the directory', async () => {
    const { directory } = setup();
    const asked = directory.mail('phone');
    directory.dispose();
    await expect(asked).rejects.toBeInstanceOf(KeysRefused);
  });
});

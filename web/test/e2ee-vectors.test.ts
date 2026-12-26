/**
 * The published test vectors (`docs/public/message-encryption-vectors.json`,
 * described in `docs/internals/message-encryption.md`) hold for this client.
 * They are not to change: other clients are written against them. A new
 * format gets new ones (`WRITE_VECTORS=1 npx vitest run test/e2ee-vectors`).
 */

import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { expect, test } from 'vitest';

import { type Credential, accountKey, approvalCode, approvalMac, certify, codeMatches, encodeCredential, readCredential, safetyNumber } from '../src/e2ee/identity';
import { CIPHERSUITE, Mls } from '../src/e2ee/mls';
import { MESSAGE_TAG, decodeContent, decodeLetter, encodeContent, encodeLetter, fromTagValue, tagValue } from '../src/e2ee/wire';
import { fromBase64Url, toBase64Url } from '../src/filecrypt';

const FILE = resolve(__dirname, '../../docs/public/message-encryption-vectors.json');
const ACCOUNT = { alice: toBase64Url(new Uint8Array(32).fill(1)), bob: toBase64Url(new Uint8Array(32).fill(2)) };

async function make() {
  const mls = await Mls.load();
  const [alice, bob] = [accountKey(ACCOUNT.alice), accountKey(ACCOUNT.bob)];
  const devices = await Promise.all(
    ([['alice', 'web-aaaaaaaa', alice], ['bob', 'web-bbbbbbbb', bob]] as const).map(async ([account, device, key]) => {
      const own = await mls.deviceKey();
      const credential: Credential = { account, device, key: key.pub, cert: certify(key, account, device, own.publicKey) };
      return { credential, own };
    }),
  );
  const [from, to] = devices as [(typeof devices)[0], (typeof devices)[0]];
  const pack = await mls.keyPackage(to.credential, to.own);
  const group = await mls.createGroup(from.credential, from.own, [mls.readPackage(pack.public)!]);
  let { state } = group;
  const messages = [];
  for (const content of [
    { to: ['alice', 'bob'] as const, text: 'Hello, Bob 👋' },
    { to: ['alice', 'bob'] as const, text: 'waves', action: true as const, reply: '01a2af984e70000d' },
    { to: ['alice', 'bob'] as const, reply: '01a2af984e70000d', react: '🎉' },
  ]) {
    const sealed = await mls.seal(state, encodeContent(content));
    state = sealed.state;
    messages.push({ content, plaintext: toBase64Url(encodeContent(content)), tag: tagValue(sealed.message) });
  }
  const pending = toBase64Url(new Uint8Array(32).fill(3));
  const code = await approvalCode(pending, new Uint8Array(5).fill(4));
  return {
    version: 1,
    ciphersuite: CIPHERSUITE,
    tag: MESSAGE_TAG,
    accounts: { alice: { secret: alice.secret, public: alice.pub }, bob: { secret: bob.secret, public: bob.pub } },
    credentials: devices.map(({ credential, own }) => ({ device_key: toBase64Url(own.publicKey), credential, identity: toBase64Url(encodeCredential(credential)) })),
    safety_number: await safetyNumber({ account: 'alice', key: alice.pub }, { account: 'bob', key: bob.pub }),
    approval: { device_key: pending, secret: toBase64Url(new Uint8Array(5).fill(4)), code, account_key: alice.pub, mac: await approvalMac(code, alice.pub, pending) },
    session: { from: 'alice/web-aaaaaaaa', to: 'bob/web-bbbbbbbb', key_package: toBase64Url(pack.public), private_keys: toBase64Url(pack.secret), key_package_ref: pack.ref, letter: encodeLetter(group.welcome!), group: group.group, messages },
  };
}

type Vectors = Awaited<ReturnType<typeof make>>;

test('the published test vectors hold', async () => {
  if (process.env.WRITE_VECTORS) writeFileSync(FILE, `${JSON.stringify(await make(), null, 2)}\n`);
  const v = JSON.parse(readFileSync(FILE, 'utf8')) as Vectors;
  expect([v.ciphersuite, v.tag]).toEqual([CIPHERSUITE, MESSAGE_TAG]);

  for (const { credential, device_key, identity } of v.credentials) {
    const owner = v.accounts[credential.account as 'alice' | 'bob'];
    expect(accountKey(owner.secret).pub).toBe(owner.public);
    expect(certify(accountKey(owner.secret), credential.account, credential.device, fromBase64Url(device_key))).toBe(credential.cert);
    expect(readCredential(fromBase64Url(identity), fromBase64Url(device_key))).toEqual(credential);
  }
  expect(await safetyNumber({ account: 'bob', key: v.accounts.bob.public }, { account: 'alice', key: v.accounts.alice.public })).toBe(v.safety_number);
  expect(await approvalCode(v.approval.device_key, fromBase64Url(v.approval.secret))).toBe(v.approval.code);
  expect(await codeMatches(v.approval.code, v.approval.device_key)).toBe(true);
  expect(await approvalMac(v.approval.code, v.approval.account_key, v.approval.device_key)).toBe(v.approval.mac);

  const mls = await Mls.load();
  const { session } = v;
  const letter = decodeLetter(session.letter)!;
  expect(letter.message).toBeUndefined();
  expect(mls.addressees(letter.welcome)).toEqual([session.key_package_ref]);
  const joined = await mls.join(letter.welcome, fromBase64Url(session.private_keys));
  expect([joined.group, `${joined.sender.account}/${joined.sender.device}`]).toEqual([session.group, session.from]);
  let { state } = joined;
  for (const { content, plaintext, tag } of session.messages) {
    const message = fromTagValue(tag)!;
    expect(mls.groupOf(message)).toBe(session.group);
    const opened = await mls.open(state, message);
    state = opened.state;
    expect(toBase64Url(opened.plaintext)).toBe(plaintext);
    expect(toBase64Url(encodeContent(content))).toBe(plaintext);
    expect(decodeContent(opened.plaintext)).toEqual(content);
    await expect(mls.open(state, message)).rejects.toThrow();
  }
});

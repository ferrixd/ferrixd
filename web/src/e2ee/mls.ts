/**
 * The few MLS (RFC 9420) operations the client uses, on `ts-mls`. A group
 * here has one sender, the device that created it, and never changes: the
 * first commit adds everybody, and a new member set is a new group. So there
 * is no order of commits to agree on, whatever happens between servers.
 */

import {
  type ClientState,
  type MlsContext,
  clientStateDecoder,
  clientStateEncoder,
  contentTypes,
  createApplicationMessage,
  createCommit,
  createGroup,
  decode,
  defaultCredentialTypes,
  defaultKeyPackageEqualityConfig,
  defaultPaddingConfig,
  encode,
  generateKeyPackageWithKey,
  generateSignatureKeyPair,
  getCiphersuiteImpl,
  getLeafNodeAt,
  joinGroup,
  keyPackageDecoder,
  keyPackageEncoder,
  makeKeyPackageRef,
  mlsMessageDecoder,
  mlsMessageEncoder,
  privateKeyPackageDecoder,
  privateKeyPackageEncoder,
  processKeyPackage,
  processPrivateMessage,
  wireformats,
} from 'ts-mls';

import { toBase64Url } from '../filecrypt';
import { type Credential, encodeCredential, readCredential } from './identity';

/** X-Wing (ML-KEM-768 and X25519), AES-256-GCM, SHA-512, Ed25519. */
export const CIPHERSUITE = 'MLS_256_XWING_AES256GCM_SHA512_Ed25519';
/** A group is replaced after this many messages: well within the message
 * keys a reader keeps when they arrive out of order. */
export const MAX_MESSAGES = 100;
/** The epoch every group stays in: after its one commit. */
const EPOCH = 1n;
const DAY = 86_400;
/** How long a key package may be used. */
const LIFETIME_DAYS = 40;

export interface DeviceKey {
  signKey: Uint8Array;
  publicKey: Uint8Array;
}

/** A key package and the private keys that belong to it. */
export interface Package {
  public: Uint8Array;
  secret: Uint8Array;
  /** What a Welcome calls it. */
  ref: string;
}

/** Another device's key package, checked. */
export interface Member {
  credential: Credential;
  package: Uint8Array;
}

export interface Opened {
  state: Uint8Array;
  plaintext: Uint8Array;
}

/** WebKit with libgcrypt (on Linux) fails to make about one Ed25519 key in
 * 140, and makes the next one. */
async function signatureKey(suite: MlsContext['cipherSuite']): Promise<DeviceKey> {
  for (let tries = 1; ; tries++) {
    try {
      return await generateSignatureKeyPair(suite);
    } catch (err) {
      if (tries === 5) throw err;
    }
  }
}

export class Mls {
  private constructor(private readonly context: MlsContext) {}

  /** Fails in a browser without Ed25519 in Web Crypto. */
  static async load(): Promise<Mls> {
    const cipherSuite = await getCiphersuiteImpl(CIPHERSUITE);
    await signatureKey(cipherSuite);
    return new Mls({
      cipherSuite,
      authService: {
        batchSize: 32,
        validateCredentialBatch: async (batches) => {
          const good = batches.flat().every(({ credential, signaturePublicKey }) => 'identity' in credential && readCredential(credential.identity, signaturePublicKey));
          return good ? { kind: 'ok' } : { kind: 'error', error: 'a device is not certified by its account' };
        },
      },
      clientConfig: {
        // No key is given up before its message can have come.
        keyRetentionConfig: { retainKeysForGenerations: MAX_MESSAGES + 28, retainKeysForEpochs: 1, maximumForwardRatchetSteps: MAX_MESSAGES * 2 },
        lifetimeConfig: { maximumTotalLifetime: BigInt((LIFETIME_DAYS + 2) * DAY), validateLifetimeOnReceive: false },
        keyPackageEqualityConfig: defaultKeyPackageEqualityConfig,
        paddingConfig: defaultPaddingConfig,
      },
    });
  }

  async deviceKey(): Promise<DeviceKey> {
    return signatureKey(this.context.cipherSuite);
  }

  private async generate(credential: Credential, key: DeviceKey) {
    const now = Math.floor(Date.now() / 1000);
    return generateKeyPackageWithKey({
      credential: { credentialType: defaultCredentialTypes.basic, identity: encodeCredential(credential) },
      signatureKeyPair: key,
      cipherSuite: this.context.cipherSuite,
      // (A day for clocks that are behind.)
      lifetime: { notBefore: BigInt(now - DAY), notAfter: BigInt(now + LIFETIME_DAYS * DAY) },
    });
  }

  async keyPackage(credential: Credential, key: DeviceKey): Promise<Package> {
    const { publicPackage, privatePackage } = await this.generate(credential, key);
    return {
      public: encode(keyPackageEncoder, publicPackage),
      secret: concat(encode(privateKeyPackageEncoder, privatePackage), encode(keyPackageEncoder, publicPackage)),
      ref: toBase64Url(await makeKeyPackageRef(publicPackage, this.context.cipherSuite.hash)),
    };
  }

  /** The device a key package belongs to; null if it is not genuine, for
   * another ciphersuite or out of date. */
  readPackage(bytes: Uint8Array): Member | null {
    const kp = decode(keyPackageDecoder, bytes);
    if (!kp || kp.cipherSuite !== this.context.cipherSuite.id || !('identity' in kp.leafNode.credential)) return null;
    const now = BigInt(Math.floor(Date.now() / 1000));
    const { notBefore, notAfter } = kp.leafNode.lifetime;
    if (notBefore > now || notAfter < now) return null;
    const credential = readCredential(kp.leafNode.credential.identity, kp.leafNode.signaturePublicKey);
    return credential && { credential, package: bytes };
  }

  /** A new group of this device and `members`, and the Welcome that lets
   * them in (none without members). A package that is not valid keeps only
   * its own device out: nobody can stop others from being written to. */
  async createGroup(credential: Credential, key: DeviceKey, members: readonly Member[]): Promise<{ group: string; state: Uint8Array; welcome: Uint8Array | null; admitted: Member[] }> {
    const { context } = this;
    const own = await this.generate(credential, key);
    const groupId = crypto.getRandomValues(new Uint8Array(16));
    const state = await createGroup({ context, groupId, keyPackage: own.publicPackage, privateKeyPackage: own.privatePackage });
    const extraProposals = [];
    const admitted: Member[] = [];
    // MLS wants every key in a group once.
    const seen = new Set([own.publicPackage.leafNode.signaturePublicKey, own.publicPackage.leafNode.hpkePublicKey, own.publicPackage.initKey].map(toBase64Url));
    for (const member of members) {
      const keyPackage = decode(keyPackageDecoder, member.package);
      if (!keyPackage) continue;
      const keys = [keyPackage.leafNode.signaturePublicKey, keyPackage.leafNode.hpkePublicKey, keyPackage.initKey].map(toBase64Url);
      if (keys.some((k) => seen.has(k))) continue;
      try {
        extraProposals.push(await processKeyPackage({ context, state, keyPackage }));
      } catch {
        continue;
      }
      admitted.push(member);
      for (const k of keys) seen.add(k);
    }
    const { newState, welcome } = await createCommit({ context, state, extraProposals, ratchetTreeExtension: true });
    return { group: toBase64Url(groupId), state: encode(clientStateEncoder, newState), welcome: welcome && admitted.length ? encode(mlsMessageEncoder, welcome) : null, admitted };
  }

  /** Which of this device's packages (by `ref`) a Welcome is for. */
  addressees(welcome: Uint8Array): string[] {
    const message = decode(mlsMessageDecoder, welcome);
    return message?.wireformat === wireformats.mls_welcome ? message.welcome.secrets.map((s) => toBase64Url(s.newMember)) : [];
  }

  /** Join a group; its one sender is the device that made it. */
  async join(welcome: Uint8Array, secret: Uint8Array): Promise<{ group: string; state: Uint8Array; sender: Credential }> {
    const message = decode(mlsMessageDecoder, welcome);
    if (message?.wireformat !== wireformats.mls_welcome) throw new Error('Not a Welcome');
    const read = privateKeyPackageDecoder(secret, 0);
    const keyPackage = read && decode(keyPackageDecoder, secret.slice(read[1]));
    if (!keyPackage) throw new Error('Malformed private key package');
    const state = await joinGroup({ context: this.context, welcome: message.welcome, keyPackage, privateKeys: read[0] });
    if (state.groupContext.epoch !== EPOCH) throw new Error('Not a group of this kind');
    const encoded = encode(clientStateEncoder, state);
    return { group: toBase64Url(state.groupContext.groupId), state: encoded, sender: this.senderOf(encoded) };
  }

  /** Encrypt in a group this device made. The new state replaces the old
   * one before the message is sent: a key is used once. */
  async seal(state: Uint8Array, plaintext: Uint8Array): Promise<{ state: Uint8Array; message: Uint8Array }> {
    const { newState, message } = await createApplicationMessage({ context: this.context, state: this.read(state), message: plaintext });
    return { state: encode(clientStateEncoder, newState), message: encode(mlsMessageEncoder, message) };
  }

  /** The group a message belongs to; null if it is none of ours. */
  groupOf(message: Uint8Array): string | null {
    const m = decode(mlsMessageDecoder, message);
    if (m?.wireformat !== wireformats.mls_private_message || m.privateMessage.contentType !== contentTypes.application || m.privateMessage.epoch !== EPOCH) return null;
    return toBase64Url(m.privateMessage.groupId);
  }

  /** Decrypt a message; the key that opens it is gone from the new state. */
  async open(state: Uint8Array, message: Uint8Array): Promise<Opened> {
    const m = decode(mlsMessageDecoder, message);
    if (m?.wireformat !== wireformats.mls_private_message || m.privateMessage.contentType !== contentTypes.application) throw new Error('Not a message');
    const result = await processPrivateMessage({ context: this.context, state: this.read(state), privateMessage: m.privateMessage });
    // Only who made the group speaks in it.
    if (result.kind !== 'applicationMessage' || result.senderLeafIndex !== 0) throw new Error('Not from the owner of the group');
    return { state: encode(clientStateEncoder, result.newState), plaintext: result.message };
  }

  /** The device a group belongs to. */
  senderOf(state: Uint8Array): Credential {
    const leaf = getLeafNodeAt(this.read(state), 0);
    const sender = 'identity' in leaf.credential && readCredential(leaf.credential.identity, leaf.signaturePublicKey);
    if (!sender) throw new Error('The sender is not certified');
    return sender;
  }

  private read(state: Uint8Array): ClientState {
    const read = decode(clientStateDecoder, state);
    if (!read) throw new Error('Damaged group state');
    return read;
  }
}

function concat(a: Uint8Array, b: Uint8Array): Uint8Array {
  const out = new Uint8Array(a.length + b.length);
  out.set(a);
  out.set(b, a.length);
  return out;
}

/** Previews of links, made by the server: this
 * client asks no site for anything. */

import { persistedSignal } from '@bquery/bquery/reactive';

import { type Message, replyTag } from './irc/message';
import { isTrustedUrl } from './trust';

export interface LinkPreview {
  title: string;
  snippet: string;
  /** The picture, if it is on this server. */
  image: string;
}

/** Whether previews are shown. */
export const showPreviews = persistedSignal('ferrix.linkPreviews', true);

/** The preview a `TAGMSG` brings, and the message it is for. Only a server
 * makes one. */
export function previewOf(msg: Message): { target: string; preview: LinkPreview } | null {
  const target = replyTag(msg.tags);
  const title = msg.tags['obsidianirc/link-preview-title'];
  if (msg.command !== 'TAGMSG' || !target || !title || msg.source?.user !== undefined) return null;
  const image = msg.tags['obsidianirc/link-preview-meta'] ?? '';
  return { target, preview: { title, snippet: msg.tags['obsidianirc/link-preview-snippet'] ?? '', image: isTrustedUrl(image) ? image : '' } };
}

/** The link in `text` its preview is about, with its fragment. Which one that
 * is must be found by the rules of `first_link` on the server: under another
 * link, the preview would say something wrong. */
export function previewedLink(text: string): string | undefined {
  for (const [found] of text.matchAll(/[hH][tT][tT][pP][sS]:\/\/[^\p{White_Space}\p{Cc}<>"`]*/gu)) {
    if (!requestable(trimLink(found.split('#')[0]!))) continue;
    const link = trimLink(found);
    return URL.canParse(link) ? link : undefined;
  }
  return undefined;
}

/** Whether the server requests `link` (`requestable` there). */
function requestable(link: string): boolean {
  const rest = link.slice('https://'.length);
  // Letters beyond ASCII are sent as `%XX` for each byte.
  const beyond = [...rest].filter((c) => c > '\x7f').join('');
  const length = link.length - beyond.length + 3 * new TextEncoder().encode(beyond).length;
  const authority = rest.split(/[/?]/, 1)[0]!;
  const [, host, port] = /^\[([^\]]*)\](?::(.*)|.*)$/.exec(authority) ?? /^([^[].*?|)(?::([^:]*))?$/.exec(authority) ?? [];
  // (A name in other letters would have to be translated first.)
  // eslint-disable-next-line no-control-regex
  const named = !!host && !/[@%]|[^\x00-\x7f]/.test(authority);
  return length <= 2048 && named && (port === undefined || /^\+?0*443$/.test(port));
}

/** `link` without the punctuation of the sentence around it. */
function trimLink(link: string): string {
  const spare = (close: string, open: string) => link.split(close).length - link.split(open).length;
  const left: Record<string, number> = { ')': spare(')', '('), ']': spare(']', '[') };
  let end = link.length;
  for (; end; end--) {
    const last = link[end - 1]!;
    if (last in left ? left[last]!-- <= 0 : !".,;:!?'*_|".includes(last)) break;
  }
  return link.slice(0, end);
}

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

/** The link in `text` its preview is about: the first one the server can
 * have read (the same rules as `first_link` there). */
export function previewedLink(text: string): string | undefined {
  // eslint-disable-next-line no-control-regex
  for (const [found] of text.matchAll(/https:\/\/[^\s<>"`\u0000-\u001f]+/gi)) {
    const link = trimLink(found.split('#')[0]!);
    if (URL.canParse(link) && /^https:\/\/[\w.[\]:-]+(?=[/?]|$)/i.test(link)) {
      const url = new URL(link);
      if (!url.port && url.href.length <= 2048) return link;
    }
  }
  return undefined;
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

import { afterEach, describe, expect, it } from 'vitest';

import { previewedLink, showPreviews } from '../src/preview';
import { setTrustedOrigins } from '../src/trust';
import { Scope } from '../src/ui/dom';
import { messagePane } from '../src/ui/messages';
import { fakeChat } from './helpers';

const TAGS = String.raw`obsidianirc/link-preview-title=An\sArticle;obsidianirc/link-preview-snippet=What\sit\ssays`;
const picture = `${location.origin}/previews/1.jpg`;

function channel() {
  const fake = fakeChat();
  setTrustedOrigins();
  fake.feed(':srv 001 me :Welcome', ':me!u@h JOIN #c');
  fake.chat.select('#c');
  const buffer = fake.chat.find('#c')!;
  const scope = new Scope();
  const pane = messagePane(scope, { chat: fake.chat, showEvents: () => true, markdown: () => true, canUpload: () => false } as unknown as Parameters<typeof messagePane>[1], buffer);
  document.body.append(pane);
  const drawn = () => new Promise((resolve) => requestAnimationFrame(() => setTimeout(resolve, 0)));
  return { ...fake, buffer, pane, drawn };
}

afterEach(() => {
  document.body.replaceChildren();
  showPreviews.value = true;
});

describe('link previews', () => {
  it('stand below their message, and can be hidden', async () => {
    const { feed, pane, drawn } = channel();
    feed('@msgid=m1 :bob!b@h PRIVMSG #c :look: https://site.test/a.', `@msgid=p1;+reply=m1;${TAGS};obsidianirc/link-preview-meta=${picture} :srv TAGMSG #c`);
    await drawn();
    const card = pane.querySelector('.link-preview')!;
    expect(card.querySelector('a')?.getAttribute('href')).toBe('https://site.test/a');
    expect(card.textContent).toBe('An ArticleWhat it says');
    expect(card.querySelector('img')?.getAttribute('src')).toBe(picture);
    showPreviews.value = false;
    await drawn();
    expect(pane.querySelector('.link-preview')).toBeNull();
  });

  it('are about the link the server read', () => {
    // (The cases of `links_are_found_in_a_sentence` in preview.rs.)
    expect(previewedLink('no https://a.test:8443/x but https://b.test/y.')).toBe('https://b.test/y');
    expect(previewedLink(`https://a.test/${'x'.repeat(2048)} https://b.test/`)).toBe('https://b.test/');
    expect(previewedLink('https://bücher.test/ (https://b.test/a_(b))')).toBe('https://b.test/a_(b)');
    // Measured as it is requested, not as the browser would tidy it up.
    const next = 'https://b.test/';
    const tidied = `https://a.test/${'x/../'.repeat(500)}`;
    expect(previewedLink(`${tidied} ${next}`)).toBe(next);
    const quoted = `https://a.test/${"'x".repeat(1000)}`;
    expect(previewedLink(`${quoted} ${next}`)).toBe(quoted);
    const long = (n: number) => `https://a.example/${'ä'.repeat(n)}`;
    expect(previewedLink(`${long(338)} ${next}`)).toBe(long(338));
    expect(previewedLink(`${long(339)} ${next}`)).toBe(next);
    expect(previewedLink(`https://u:p@a.test/ https://a%41.test/ https:// ${next}`)).toBe(next);
    expect(previewedLink(`https://a.test:443/x ${next}`)).toBe('https://a.test:443/x');
    expect(previewedLink(`https://[2001:db8::1]/x ${next}`)).toBe('https://[2001:db8::1]/x');
    expect(previewedLink(`https://a.test/\u0085x ${next}`)).toBe('https://a.test/');
    // One the server takes and the browser does not: no other instead.
    expect(previewedLink(`https://a|b.test/ ${next}`)).toBeUndefined();
    expect(previewedLink('http://b.test/')).toBeUndefined();
  });

  it('lead to the place in the page', () => {
    expect(previewedLink('https://b.test/x?#top')).toBe('https://b.test/x?#top');
    expect(previewedLink('(see https://b.test/x#a_(b)).')).toBe('https://b.test/x#a_(b)');
  });

  it('load no picture from another host', async () => {
    const { feed, pane, drawn } = channel();
    feed('@msgid=m1 :bob!b@h PRIVMSG #c :https://site.test/', `@+reply=m1;${TAGS};obsidianirc/link-preview-meta=https://other.test/1.jpg :srv TAGMSG #c`);
    await drawn();
    expect(pane.querySelector('.link-preview')).not.toBeNull();
    expect(pane.querySelector('.link-preview img')).toBeNull();
  });

  it('are not taken from users', () => {
    const { feed, buffer } = channel();
    feed('@msgid=m1 :bob!b@h PRIVMSG #c :https://site.test/', `@+reply=m1;${TAGS} :eve!e@h TAGMSG #c`);
    expect(buffer.lines.value.some((l) => l.preview)).toBe(false);
  });

  it('come with their message in the history', () => {
    const { feed, buffer } = channel();
    // The preview of a message that is not loaded waits for it.
    feed(`@+reply=m0;${TAGS} :srv TAGMSG #c`);
    feed(
      ':srv BATCH +h chathistory #c',
      '@batch=h;msgid=m0;time=2026-01-01T00:00:00.000Z :bob!b@h PRIVMSG #c :https://site.test/0',
      '@batch=h;msgid=m1;time=2026-01-01T00:00:01.000Z :bob!b@h PRIVMSG #c :https://site.test/1',
      `@batch=h;msgid=p1;draft/chathistory-context;time=2026-01-01T00:00:02.000Z;+reply=m1;${TAGS} :srv TAGMSG #c`,
      ':srv BATCH -h',
    );
    expect(buffer.lines.value.flatMap((l) => (l.msgid ? [[l.msgid, l.preview?.title]] : []))).toEqual([
      ['m0', 'An Article'],
      ['m1', 'An Article'],
    ]);
  });
});

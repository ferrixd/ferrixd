/** Other people: moderation, ignoring, invitations, the member list, the
 * channel list, and what tells others about oneself. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { formatDateTime } from '../src/dates';
import type { Message } from '../src/irc/message';
import { sendTyping } from '../src/state';
import { openChannelSettings } from '../src/ui/channel-settings';
import { openChannels } from '../src/ui/channels';
import { Scope } from '../src/ui/dom';
import { memberList } from '../src/ui/members';
import { command, messagePane } from '../src/ui/messages';
import { openProfileCard } from '../src/ui/profile';
import { fakeCalls, fakeChat, serve, settled } from './helpers';

const button = (text: string, root: ParentNode = document) => [...root.querySelectorAll<HTMLButtonElement>('button')].find((b) => (b.getAttribute('aria-label') ?? b.textContent)?.trim() === text && !b.closest('[hidden]'));

/** In #c, with bob (logged in) and ann (not). */
function inChannel(prefix = '@', answer: (msg: Message) => string[] | undefined = () => undefined) {
  const fake = fakeChat();
  serve(fake, (msg) => answer(msg) ?? (msg.command === 'USERHOST' ? [`:srv 302 me :${msg.params[0]}=+user@host.example`] : undefined));
  const { client } = fake.chat;
  client.isupport.set('EXTBAN', '~,am');
  client.isupport.set('CHANMODES', 'beI,k,l,CMWacimnpqst');
  client.isupport.set('MODES', '6');
  client.isupport.set('SILENCE', '32');
  client.state.value = 'connected';
  fake.feed(':srv 001 me :Welcome', ':srv 422 me :No MOTD', ':me!u@h JOIN #c', `:srv 353 me = #c :${prefix}me bob ann`, ':srv 366 me #c :End', ':bob!b@h ACCOUNT bobacc');
  fake.chat.select('#c');
  fake.sent.length = 0;
  return { ...fake, c: fake.chat.find('#c')! };
}
const plain = (sent: string[]) => sent.map((l) => l.replace(/^@\S+ /, ''));

beforeEach(() => localStorage.clear());
afterEach(() => {
  for (const dialog of document.querySelectorAll('dialog')) dialog.remove();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('moderation', () => {
  it('has a command for everything an operator does to people', async () => {
    const { chat, c, sent } = inChannel('@', (msg) => (msg.command === 'MODE' && msg.params[1] === 'b' ? [':srv 367 me #c ~a:bobacc me!u@h 1700000000', ':srv 367 me #c ~m:ann!*@* me!u@h 1700000001', ':srv 368 me #c :End'] : undefined));
    const run = async (line: string) => {
      sent.length = 0;
      command(chat, c, line);
      await settled();
      await settled();
      return plain(sent).filter((l) => !/USERHOST|MODE #c b$/.test(l));
    };
    expect(await run('kick bob go away')).toEqual(['KICK #c bob :go away']);
    // By account where there is one, else by host.
    expect(await run('ban bob')).toEqual(['MODE #c +b ~a:bobacc']);
    expect(await run('ban ann')).toEqual(['MODE #c +b *!*@host.example']);
    expect(await run('mute ann')).toEqual(['MODE #c +b ~m:*!*@host.example']);
    expect(await run('ban *!*@evil.example')).toEqual(['MODE #c +b *!*@evil.example']);
    // A host or a range is no nick.
    expect(await run('ban evil.example')).toEqual(['MODE #c +b *!*@evil.example']);
    expect(await run('mute 192.0.2.0/24')).toEqual(['MODE #c +b ~m:*!*@192.0.2.0/24']);
    expect(await run('unban bob')).toEqual(['MODE #c -b ~a:bobacc']);
    expect(await run('unmute ann')).toEqual(['MODE #c -b ~m:ann!*@*']);
    expect(await run('op bob ann')).toEqual(['MODE #c +oo bob ann']);
    expect(await run('devoice bob')).toEqual(['MODE #c -v bob']);
    expect(await run('mode +i')).toEqual(['MODE #c +i']);
    expect(await run('mode #d +m')).toEqual(['MODE #d +m']);
    expect(await run('invite dave')).toEqual(['INVITE dave #c']);
    expect(() => command(chat, c, 'kick')).toThrow(/needs: nick/);
    expect(() => command(chat, chat.server, 'kick bob')).toThrow(/channel you are in/);
    expect(await run('unban nobody')).toEqual([]);
    expect(chat.toasts.value.at(-1)?.text).toContain('No ban for nobody');
  });

  it('lifts a ban by the mask it was set with', async () => {
    // (The server completes the mask before it lists it.)
    const { chat, c, sent } = inChannel('@', (msg) => (msg.command === 'MODE' && msg.params[1] === 'b' ? [':srv 367 me #c *!*@spam.example me!u@h 1700000000', ':srv 367 me #c spam*!*@* me!u@h 1700000001', ':srv 368 me #c :End'] : undefined));
    for (const [typed, listed] of [['*@spam.example', '*!*@spam.example'], ['spam*', 'spam*!*@*'], ['spam.example', '*!*@spam.example']]) {
      sent.length = 0;
      command(chat, c, `unban ${typed}`);
      await settled();
      await settled();
      expect(plain(sent).at(-1)).toBe(`MODE #c -b ${listed}`);
    }
  });

  it('does not take somebody for the last one with that nick', async () => {
    let account = 'bobacc';
    const { chat, c, sent, feed } = inChannel('@', (msg) => (msg.command === 'WHO' ? [`:srv 354 me 913 #c bob H ${account}`, ':srv 315 me #c :End'] : undefined));
    chat.client.isupport.set('WHOX', '');
    const ban = async () => {
      sent.length = 0;
      command(chat, c, 'ban bob');
      await settled();
      await settled();
      return plain(sent).filter((l) => l.startsWith('MODE'));
    };
    expect(await ban()).toEqual(['MODE #c +b ~a:bobacc']);
    // After a reconnect, before and after the server says who it is.
    account = '0';
    chat.client.state.value = 'disconnected';
    chat.client.state.value = 'connected';
    feed(':me!u@h JOIN #c', ':srv 353 me = #c :@me bob ann');
    chat.active.value = chat.server.name.value;
    feed(':srv 366 me #c :End');
    expect(await ban()).toEqual(['MODE #c +b *!*@host.example']);
    c.setMembers((m) => m.set('bob', { ...m.get('bob')!, account: 'bobacc' }));
    chat.select('#c');
    chat.presence.look(c);
    await settled();
    expect(await ban()).toEqual(['MODE #c +b *!*@host.example']);
  });

  it('/mode shows the modes, and sets those of the user', () => {
    const { chat, c, feed, sent } = inChannel();
    command(chat, c, 'mode');
    expect(plain(sent)).toEqual(['MODE #c']);
    feed(':srv 324 me #c +ntl 5');
    expect(c.lines.value.at(-1)?.text).toBe('#c +ntl 5');
    expect(c.modes.value.get('l')).toBe('5');
    sent.length = 0;
    command(chat, c, 'mode me +w');
    command(chat, chat.server, 'mode me -w');
    expect(plain(sent)).toEqual(['MODE me +w', 'MODE me -w']);
  });

  it('is on the profile card for operators only', async () => {
    const { chat, c, sent, feed } = inChannel('');
    openProfileCard(chat, 'bob', { channel: c });
    expect(document.querySelector<HTMLElement>('.moderation')?.hidden).toBe(true);
    feed(':srv MODE #c +o me');
    vi.stubGlobal('confirm', () => true);
    button('Ban')?.click();
    await settled();
    expect(plain(sent).filter((l) => /^(MODE|KICK)/.test(l))).toEqual(['MODE #c +b ~a:bobacc', 'KICK #c bob']);
  });

  it('ends a ban or mute by itself, where the server can', async () => {
    const { chat, c, sent } = inChannel();
    const run = async (line: string) => {
      sent.length = 0;
      command(chat, c, line);
      await settled();
      await settled();
      return plain(sent).filter((l) => /^(MODE|KICK)/.test(l));
    };
    // (Better no ban than one that stays.)
    expect(await run('ban bob 30m')).toEqual([]);
    expect(chat.toasts.value.at(-1)?.text).toBe('This server cannot end a ban by itself.');
    chat.client.isupport.set('EXTBAN', '~,amt');
    expect(await run('ban bob 30m')).toEqual(['MODE #c +b ~t:30:~a:bobacc']);
    expect(await run('ban bob 90')).toEqual(['MODE #c +b ~t:90:~a:bobacc']);
    expect(await run('mute ann 2h')).toEqual(['MODE #c +b ~t:120:~m:*!*@host.example']);
    expect(await run('mute evil.example 1w')).toEqual(['MODE #c +b ~t:10080:~m:*!*@evil.example']);
    expect(await run('ban bob ')).toEqual(['MODE #c +b ~a:bobacc']);
    // Another word is a mistake. (Better no ban than one that stays.)
    for (const verb of ['ban', 'mute']) {
      for (const other of ['spam', '2hours', '0', '0d', '-5', '1y', '30m!']) {
        sent.length = 0;
        expect(() => command(chat, c, `${verb} bob ${other}`)).toThrow(`/${verb} needs: nick [30m|2h|1d]`);
        await settled();
        expect(plain(sent)).toEqual([]);
      }
    }

    // On the profile card it asks for how long.
    const choose = async (action: string, minutes: string) => {
      sent.length = 0;
      openProfileCard(chat, 'bob', { channel: c });
      button(action)?.click();
      const sheet = document.querySelector<HTMLDialogElement>('dialog.ask-ban')!;
      expect(sheet.textContent).toContain('bob');
      sheet.querySelector('select')!.value = minutes;
      sheet.querySelector<HTMLButtonElement>('button[type="submit"]')!.click();
      await settled();
      expect(document.querySelector('dialog')).toBeNull();
      return plain(sent).filter((l) => /^(MODE|KICK)/.test(l));
    };
    expect(await choose('Ban', '1440')).toEqual(['MODE #c +b ~t:1440:~a:bobacc', 'KICK #c bob']);
    expect(await choose('Ban', '')).toEqual(['MODE #c +b ~a:bobacc', 'KICK #c bob']);
    expect(await choose('Mute', '10')).toEqual(['MODE #c +b ~t:10:~m:~a:bobacc']);
    sent.length = 0;
    openProfileCard(chat, 'bob', { channel: c });
    button('Ban')?.click();
    button('Cancel')?.click();
    await settled();
    expect(plain(sent).filter((l) => /^(MODE|KICK)/.test(l))).toEqual([]);
  });

  it('acts on the person that was chosen, not on whoever has the nick by then', async () => {
    const lines = (sent: string[]) => plain(sent).filter((l) => /^(MODE|KICK)/.test(l));
    const cases: [string, string[], string[] | null][] = [
      ['stays', [], ['MODE #c +b ~a:bobacc', 'KICK #c bob']],
      ['is renamed', [':bob!b@h NICK robert'], ['MODE #c +b ~a:bobacc', 'KICK #c robert']],
      ['is renamed, and the nick is taken', [':bob!b@h NICK robert', ':ann!a@h NICK bob'], ['MODE #c +b ~a:bobacc', 'KICK #c robert']],
      ['changes in other ways', [':bob!b@h AWAY :tea', ':srv MODE #c +v bob', ':srv 353 me = #c :@me +bob ann', ':srv 366 me #c :End'], ['MODE #c +b ~a:bobacc', 'KICK #c bob']],
      ['leaves', [':bob!b@h QUIT :bye'], ['MODE #c +b *!*@host.example']],
      ['leaves, and the nick is taken', [':bob!b@h QUIT :bye', ':ann!a@h NICK bob'], null],
      ['leaves, and another one comes', [':bob!b@h PART #c', ':bob!x@y JOIN #c'], null],
      // (Nobody knows who has the nick after that.)
      ['is there after we were away', [':me!u@h PART #c', ':me!u@h JOIN #c', ':srv 353 me = #c :@me bob', ':srv 366 me #c :End'], null],
      ['is there when we connect again', [':me!u@h JOIN #c', ':srv 353 me = #c :@me bob', ':srv 366 me #c :End'], null],
    ];
    for (const timed of [true, false]) {
      for (const [what, meanwhile, expected] of cases) {
        const { chat, c, sent, feed } = inChannel();
        chat.client.isupport.set('EXTBAN', timed ? '~,amt' : '~,am');
        const news = () => feed(...meanwhile, ':srv MODE #c +o me');
        // (The question of the browser lets nothing happen meanwhile.)
        vi.stubGlobal('confirm', () => true);
        openProfileCard(chat, 'bob', { channel: c });
        if (timed) button('Ban')?.click();
        news();
        sent.length = 0;
        if (timed) document.querySelector<HTMLButtonElement>('dialog.ask-ban button[type="submit"]')!.click();
        else button('Ban')?.click();
        await settled();
        await settled();
        const found = lines(sent);
        expect(found, `${what}, timed: ${timed}`).toEqual(expected ?? []);
        const said = chat.toasts.peek().some((toast) => toast.text === 'bob is not the person you chose any more. Nothing was done.');
        expect(said, what).toBe(!expected);
        for (const dialog of document.querySelectorAll('dialog')) dialog.remove();
      }
    }
    // Whoever came after us is told apart, too, and so is who takes the nick
    // while the ban is on its way: they are not kicked for it.
    const other = [':bob!b@h PART #c', ':bob!x@y JOIN #c'];
    for (const late of [false, true]) {
      const { chat, c, sent, feed } = inChannel();
      chat.client.isupport.set('EXTBAN', '~,amt');
      feed(...other);
      openProfileCard(chat, 'bob', { channel: c });
      button('Ban')?.click();
      sent.length = 0;
      if (!late) feed(...other);
      document.querySelector<HTMLButtonElement>('dialog.ask-ban button[type="submit"]')!.click();
      if (late) feed(...other);
      await settled();
      await settled();
      expect(lines(sent)).toEqual(late ? ['MODE #c +b *!*@host.example'] : []);
      for (const dialog of document.querySelectorAll('dialog')) dialog.remove();
    }
    // The other buttons, too.
    vi.stubGlobal('prompt', () => 'spam');
    for (const action of ['Kick', 'Mute', 'Make operator', 'Give voice']) {
      for (const [meanwhile, nick] of [[[':bob!b@h NICK robert', ':ann!a@h NICK bob'], 'robert'], [[':bob!b@h QUIT', ':ann!a@h NICK bob'], null]] as const) {
        const { chat, c, sent, feed } = inChannel();
        openProfileCard(chat, 'bob', { channel: c });
        feed(...meanwhile);
        sent.length = 0;
        expect(button(action), action).toBeDefined();
        button(action)?.click();
        await settled();
        const found = lines(sent);
        expect(found.length, `${action}: ${found}`).toBe(nick ? 1 : 0);
        if (nick) expect(found[0]).toMatch(action === 'Mute' ? /~a:bobacc$/ : / robert\b/);
        for (const dialog of document.querySelectorAll('dialog')) dialog.remove();
      }
    }
  });

  it('shows when a ban or mute ends, and lifts it before', async () => {
    const until = '2027-01-31T18:00:00Z';
    const { chat, c, sent } = inChannel('@', (msg) =>
      msg.command !== 'MODE' || msg.params.length > 2
        ? undefined
        : msg.params.length === 1
          ? [':srv 324 me #c +n']
          : [`:srv 367 me #c ~t:${until}:~a:bobacc me!u@h 1700000003`, `:srv 367 me #c ~t:${until}:~m:*!*@evil.example me!u@h 1700000002`, ':srv 367 me #c ann!*@* me!u@h 1700000001', ':srv 368 me #c :End'],
    );
    chat.client.isupport.set('EXTBAN', '~,amt');
    const scope = new Scope();
    await openChannelSettings(chat, c, scope);
    await settled();
    const [bob, evil, ann] = [...document.querySelectorAll('.ban-list li')].map((li) => li.textContent ?? '');
    const shown = `until ${formatDateTime(Date.parse(until))}`;
    expect(bob).toMatch(/^~a:bobaccBanned/);
    expect(evil).toMatch(/^\*!\*@evil\.exampleMuted/);
    expect(bob).toContain(shown);
    expect(evil).toContain(shown);
    expect(ann).not.toContain('until');

    sent.length = 0;
    (document.getElementById('channel-ban') as HTMLInputElement).value = 'zoe.example';
    (document.getElementById('channel-ban-length') as HTMLSelectElement).value = '60';
    button('Mute')?.click();
    await settled();
    expect(plain(sent)).toContain('MODE #c +b ~t:60:~m:*!*@zoe.example');
    scope.dispose();
    for (const line of ['unban bob', 'unmute evil.example']) command(chat, c, line);
    await settled();
    await settled();
    expect(plain(sent)).toContain(`MODE #c -b ~t:${until}:~a:bobacc`);
    expect(plain(sent)).toContain(`MODE #c -b ~t:${until}:~m:*!*@evil.example`);
  });

  it('says what went wrong in plain words', () => {
    const { chat, feed } = inChannel('');
    feed(":srv 482 me #c :You're not channel operator");
    expect(chat.toasts.value.at(-1)).toMatchObject({ kind: 'error', text: 'Only operators of #c may do that.' });
  });

  it('includes the settings of the channel', async () => {
    const { chat, c, sent, feed } = inChannel('@', (msg) => {
      if (msg.command !== 'MODE') return undefined;
      if (msg.params.length === 1) return [':srv 324 me #c +ntk old'];
      return msg.params[1] === 'b' ? [':srv 367 me #c *!*@evil.example bob!b@h 1700000000', ':srv 368 me #c :End'] : undefined;
    });
    feed(':srv 332 me #c :Welcome');
    const scope = new Scope();
    await openChannelSettings(chat, c, scope);
    await settled();
    const input = (id: string) => document.getElementById(id) as HTMLInputElement;
    expect(input('channel-topic').value).toBe('Welcome');
    expect(input('channel-key').value).toBe('old');
    expect(input('channel-mode-n').checked).toBe(true);
    expect(document.querySelector('.ban-list')?.textContent).toContain('*!*@evil.example');
    sent.length = 0;
    button('Remove the entry for *!*@evil.example')?.click();
    expect(plain(sent)).toContain('MODE #c -b *!*@evil.example');

    input('channel-topic').value = 'New topic';
    expect(document.querySelector('label[for="channel-mode-M"]')?.textContent).toContain('Writing needs an account');
    input('channel-mode-m').checked = true;
    input('channel-mode-M').checked = true;
    expect(document.querySelector('label[for="channel-mode-c"]')?.textContent).toContain('No messages with colors');
    input('channel-mode-c').checked = true;
    input('channel-mode-t').checked = false;
    input('channel-key').value = 'new';
    input('channel-limit').value = '50';
    sent.length = 0;
    button('Save')?.click();
    expect(plain(sent)).toEqual(['TOPIC #c :New topic', 'MODE #c -k old', 'MODE #c +mMclk-t 50 new']);
    scope.dispose();
  });

  it('tells ranks, lists and names of one character from settings with a letter', async () => {
    const { chat, c, sent, feed } = inChannel('@', (msg) => {
      if (msg.command === 'PROP' && msg.params.length === 1) return [':srv 961 me #c noextmsg', ':srv 960 me #c :End'];
      return msg.command === 'MODE' && msg.params.length === 1 ? [':srv 324 me #c +n'] : undefined;
    });
    feed(':srv 964 me 5:op=@o 5:example.org/founder 1:example.org/quiet 4:noextmsg=n 4:x');
    // The modes of users have names, too. They are no modes of channels.
    feed(':srv 965 me 4:invisible=i 4:bot=B', ':me!u@h PROP me +invisible +bot');
    expect([...chat.client.modeNames.keys()]).toEqual(['op', 'example.org/founder', 'example.org/quiet', 'noextmsg', 'x']);
    expect(c.modes.peek().size).toBe(0);
    feed(':me!u@h PROP #c +example.org/founder=bob +example.org/quiet=a!*@* +op=bob');
    expect(c.modes.peek().size).toBe(0);
    expect(c.members.peek().get('bob')?.prefix).toBe('@');

    const scope = new Scope();
    await openChannelSettings(chat, c, scope);
    (document.getElementById('channel-mode-x') as HTMLInputElement).checked = true;
    (document.getElementById('channel-mode-n') as HTMLInputElement).checked = false;
    sent.length = 0;
    button('Save')?.click();
    expect(plain(sent)).toEqual(['PROP #c +x', 'MODE #c -n']);
    scope.dispose();
  });

  it('offers a mode that is rare only where the server has it', async () => {
    const { chat, c, feed } = inChannel('@', (msg) => (msg.command === 'MODE' && msg.params.length === 1 ? [':srv 324 me #c +n'] : undefined));
    const shown = async (mode: string) => {
      const scope = new Scope();
      await openChannelSettings(chat, c, scope);
      const input = document.getElementById(`channel-mode-${mode}`);
      scope.dispose();
      document.querySelector('dialog')?.remove();
      return input !== null;
    };
    expect(await shown('M')).toBe(true);
    chat.client.isupport.set('CHANMODES', 'beI,k,l,imnpst');
    expect([await shown('M'), await shown('W'), await shown('m')]).toEqual([false, false, true]);
    // `+M` of another server, by its name.
    feed(':srv 964 me 4:noextmsg=n 4:example.org/operpeace=M');
    expect(await shown('M')).toBe(true);
    feed(':srv 964 me 4:noextmsg=n 4:obsidianirc/regonlyspeak=R');
    expect(await shown('R')).toBe(true);
  });

  it('offers the switch for colors only where the server has it', async () => {
    const { chat, c, feed } = inChannel('@', (msg) => (msg.command === 'MODE' && msg.params.length === 1 ? [':srv 324 me #c +n'] : undefined));
    const labels = async (mode: string) => {
      const scope = new Scope();
      await openChannelSettings(chat, c, scope);
      const label = document.querySelector(`label[for="channel-mode-${mode}"]`)?.textContent;
      scope.dispose();
      document.querySelector('dialog')?.remove();
      return label;
    };
    expect(await labels('c')).toContain('No messages with colors');
    chat.client.isupport.set('CHANMODES', 'beI,k,l,imnpst');
    expect(await labels('c')).toBeUndefined();
    expect(await labels('m')).toBeDefined();
    // As a list, or with a parameter, it is no switch.
    chat.client.isupport.set('CHANMODES', 'beI,k,cl,imnpst');
    expect(await labels('c')).toBeUndefined();
    // The name decides, not the letter.
    feed(':srv 964 me 4:noextmsg=n 4:example.org/calm=c 4:obsidianirc/nocolor=S');
    expect(await labels('c')).toContain('example.org/calm');
    expect(await labels('S')).toContain('No messages with colors');
  });

  it('shows modes it does not know by their names', async () => {
    const { chat, c, sent, feed } = inChannel('@', (msg) => {
      if (msg.command === 'PROP' && msg.params.length === 1) return [':srv 961 me #c noextmsg example.org/calm', ':srv 960 me #c :End'];
      return msg.command === 'MODE' && msg.params.length === 1 ? [':srv 324 me #c +nR'] : undefined;
    });
    feed(':srv 964 me * 5:op=o 1:ban=b 2:key=k 3:limit=l 4:moderated=m 9:later=x', ':srv 964 me 4:noextmsg=n 4:regonly=R 4:example.org/calm 4:ferrix.chat/quiet=q 4:ferrix.chat/nolinkpreviews=W 4:example.org/colorless=C 4:secret=S');
    // Changes come as PROP.
    feed(':bob!b@h PROP #c +moderated +limit=5 +op=bob', ':bob!b@h PROP #c -limit -example.org/calm +example.org/loud=3');
    expect([...c.modes.peek()]).toEqual([['m', ''], ['example.org/loud', '3']]);
    expect(c.members.peek().get('bob')?.prefix).toBe('@');
    expect(c.lines.peek().at(-1)?.text).toBe('-limit -example.org/calm +example.org/loud=3');

    const scope = new Scope();
    await openChannelSettings(chat, c, scope);
    const input = (id: string) => document.getElementById(id) as HTMLInputElement;
    expect(input('channel-mode-R').checked).toBe(true);
    expect(document.querySelector('label[for="channel-mode-R"]')?.textContent).toBe('regonly +R');
    expect(input('channel-mode-example.org/calm').checked).toBe(true);
    expect(input('channel-mode-q')).toBeNull();
    // The name says what a letter means here. What the server lacks is not shown.
    const label = (mode: string) => document.querySelector(`label[for="channel-mode-${mode}"]`)?.textContent;
    expect([label('C'), label('W'), label('S'), label('s'), label('t')]).toEqual(['example.org/colorless +C', 'No link previews +W', 'Secret: not in the channel list +S', undefined, undefined]);
    input('channel-mode-R').checked = false;
    input('channel-mode-example.org/calm').checked = false;
    sent.length = 0;
    button('Save')?.click();
    expect(plain(sent)).toEqual(['PROP #c -example.org/calm', 'MODE #c -R']);
    scope.dispose();
  });

  it('saves more settings than one MODE takes', async () => {
    const { chat, c, sent } = inChannel('@', (msg) => (msg.command === 'MODE' && msg.params.length === 1 ? [':srv 324 me #c +nt'] : undefined));
    const scope = new Scope();
    await openChannelSettings(chat, c, scope);
    await settled();
    for (const mode of 'imntspC') (document.getElementById(`channel-mode-${mode}`) as HTMLInputElement).checked = !'nt'.includes(mode);
    (document.getElementById('channel-limit') as HTMLInputElement).value = '50';
    sent.length = 0;
    button('Save')?.click();
    expect(plain(sent)).toEqual(['MODE #c +imspCl 50', 'MODE #c -nt']);
    scope.dispose();
  });

  it('lets an operator delete the messages of others, while they are one', () => {
    const { chat, c, sent, feed } = inChannel('@');
    const scope = new Scope();
    const pane = messagePane(scope, { chat, showEvents: () => true, markdown: () => false, canUpload: () => false, uploadTarget: () => null }, c);
    feed('@msgid=m1 :bob!b@h PRIVMSG #c :nonsense');
    const ask = vi.fn((_question?: string) => true);
    vi.stubGlobal('confirm', ask);
    button('Delete', pane)?.click();
    expect(ask).toHaveBeenCalledWith(expect.stringContaining('bob'));
    expect(plain(sent)).toContain('REDACT #c m1');
    feed(':srv MODE #c -o me');
    expect(button('Delete', pane)).toBeUndefined();
    feed(':srv MODE #c +o me');
    expect(button('Delete', pane)).toBeDefined();
    scope.dispose();
  });
});

describe('invitations', () => {
  it('to oneself come with a way to join', () => {
    const { chat, feed, sent } = inChannel();
    feed(':bob!b@h INVITE me #party');
    const toast = chat.toasts.value.at(-1);
    expect(toast?.action?.label).toContain('#party');
    toast?.action?.run();
    expect(sent.at(-1)).toBe('JOIN #party');
  });

  it('to others are only reported', () => {
    const { chat, feed, c } = inChannel();
    const before = chat.toasts.value.length;
    feed(':bob!b@h INVITE dave #c');
    expect(chat.toasts.value).toHaveLength(before);
    expect(c.lines.value.at(-1)?.text).toBe('bob invited dave');
  });
});

describe('ignoring somebody', () => {
  it('takes a nick to ignore, not a mask', () => {
    const { chat, c, sent } = inChannel();
    for (const who of ['*', '*!*@evil.example']) expect(() => command(chat, c, `ignore ${who}`)).toThrow(/nickname/);
    expect(chat.ignored.people.value).toEqual([]);
    expect(sent.some((l) => l.includes('SILENCE'))).toBe(false);
  });

  it('hides what they say, do and ask for, now and before', () => {
    const { chat, c, feed, sent } = inChannel();
    chat.client.account.value = 'alice';
    feed('@msgid=m1 :ann!a@h PRIVMSG #c :hello', '@msgid=m2 :bob!b@h PRIVMSG #c :spam', '@+draft/react=👎;+draft/reply=m1 :bob!b@h TAGMSG #c');
    command(chat, c, 'ignore bob');
    expect(sent.some((l) => l.endsWith('SILENCE +bob!*@*'))).toBe(true);
    const texts = () => c.lines.value.filter((l) => l.kind === 'privmsg').map((l) => l.text);
    expect(texts()).toEqual(['hello']);
    expect(c.lines.value.find((l) => l.msgid === 'm1')?.reactions).toEqual({});
    feed('@msgid=m3 :bob!b@h PRIVMSG #c :more', '@+typing=active :bob!b@h TAGMSG #c', '@+draft/react=👎;+draft/reply=m1 :bob!b@h TAGMSG #c', ':bob!b@h PRIVMSG me :psst', ':bob!b@h INVITE me #x');
    expect(texts()).toEqual(['hello']);
    expect(c.typing.value).toEqual([]);
    expect(chat.find('bob')).toBeUndefined();
    expect(chat.toasts.value.some((toast) => toast.action?.label.includes('#x'))).toBe(false);
    // Kept, and for the same person under another nick.
    expect(localStorage.getItem('ferrix.ignored')).toContain('bobacc');
    feed(':bob!b@h NICK robert', '@msgid=m4 :robert!b@h PRIVMSG #c :me again');
    expect(texts()).toEqual(['hello']);
    chat.toasts.value.findLast((toast) => toast.action?.label === 'Undo')?.action?.run();
    feed('@msgid=m5 :robert!b@h PRIVMSG #c :thanks');
    expect(texts()).toContain('thanks');
    expect(sent.some((l) => l.includes('SILENCE -'))).toBe(true);
  });

  it('stays with the guest who did, unless they get an account', () => {
    const guest = inChannel();
    command(guest.chat, guest.c, 'ignore bob');
    expect(guest.chat.ignored.has('bob')).toBe(true);
    // Somebody logs in to an account in the same browser.
    const other = fakeChat();
    other.chat.client.account.value = 'alice';
    other.chat.client.state.value = 'connected';
    expect(other.chat.ignored.people.value).toEqual([]);
    // The guest registers.
    guest.chat.client.account.value = 'guesty';
    expect(guest.chat.ignored.has('bob')).toBe(true);
  });

  it('includes their calls', () => {
    const { calls, feed } = fakeCalls();
    calls.ignores = (nick) => nick === 'bob';
    feed(':bob!b@h CALL INVITE g1 #c audio');
    expect(calls.ringing.value).toEqual([]);
    calls.ignores = () => false;
    feed(':bob!b@h CALL INVITE g1 #c audio');
    expect(calls.ringing.value).toHaveLength(1);
  });
});

describe('announcements of the server', () => {
  it('are shown, and the answers to requests of the client are not', () => {
    const { chat, feed } = inChannel();
    feed(':oper!o@h WALLOPS :Maintenance at noon');
    expect(chat.toasts.value.at(-1)?.text).toContain('Maintenance at noon');
    const shown = chat.toasts.value.length;
    feed(':srv WARN * SOMETHING :Careful');
    expect(chat.toasts.value.length + chat.server.lines.value.length).toBeGreaterThan(shown);
    expect(JSON.stringify([chat.toasts.value.map((toast) => toast.text), chat.server.lines.value.map((l) => l.text)])).toContain('Careful');
    const before = chat.toasts.value.length;
    feed(':srv NOTE ACCOUNT TOKEN alice secret-token :Valid for 12 hours');
    expect(JSON.stringify([chat.toasts.value.map((toast) => toast.text), chat.server.lines.value.map((l) => l.text)])).not.toContain('secret-token');
    expect(chat.toasts.value).toHaveLength(before);
  });

  it('are asked for (+w)', () => {
    const { sent, feed } = inChannel();
    feed(':srv 001 me :Welcome', ':srv 422 me :No MOTD');
    expect(sent).toContain('MODE me +w');
  });
});

describe('the typing notice', () => {
  afterEach(() => (sendTyping.value = true));

  it('is not sent for commands, or when it is switched off', () => {
    const { chat, c, sent } = inChannel();
    const notices = () => sent.filter((l) => l.includes('+typing=')).length;
    chat.typing(c, '/quote something');
    expect(notices()).toBe(0);
    sendTyping.value = false;
    chat.typing(c, 'hello');
    expect(notices()).toBe(0);
    expect(localStorage.getItem('ferrix.sendTyping')).toBe('false');
    sendTyping.value = true;
    chat.typing(c, 'hello');
    expect(notices()).toBe(1);
  });

  it('is refused without a word, and answers nothing else', () => {
    const { chat, c, sent, feed } = inChannel();
    const { caps } = chat.client as unknown as { caps: Set<string> };
    for (const cap of ['echo-message', 'labeled-response']) caps.add(cap);
    feed('@msgid=m1 :bob!b@h PRIVMSG #c :one');
    const log = () => chat.server.lines.value.length;
    const before = log();
    const waiting = (chat as unknown as { pendingReacts: Map<string, unknown> }).pendingReacts;
    chat.react(c, 'm1', '👍');
    chat.typing(c, 'hello');
    const label = /label=([^; ]+)/.exec(sent.findLast((l) => l.includes('+typing='))!)![1];
    feed(`@label=${label} :srv 404 me #c :Cannot send to channel (+m)`, `@label=${label} :srv FAIL TAGMSG SOMETHING #c :No`);
    expect([chat.toasts.value, log(), waiting.size]).toEqual([[], before, 1]);
    // A refusal of anything else is told.
    feed(':srv 404 me #c :Cannot send to channel (+m)');
    expect([chat.toasts.value.length, log(), waiting.size]).toEqual([1, before + 1, 0]);
  });

  it('has no label where the server knows none', () => {
    const { chat, c, sent } = inChannel();
    (chat.client as unknown as { caps: Set<string> }).caps.delete('labeled-response');
    chat.typing(c, 'hello');
    expect(sent.findLast((l) => l.includes('+typing='))).toBe('@+typing=active TAGMSG #c');
  });
});

describe('the member list', () => {
  it('scrolls through and finds thousands of people', () => {
    const { chat, c } = inChannel();
    c.setMembers((m) => {
      for (let i = 0; i < 4997; i++) m.set(`user${i}`, { nick: `user${i}`, prefix: '', away: false });
    });
    const scope = new Scope();
    const open = vi.fn();
    const list = memberList(scope, chat, () => c, open);
    document.body.append(list);
    expect(list.querySelector('h2')?.textContent).toBe('Members (5000)');
    const nicks = () => [...list.querySelectorAll('.member-name')].map((el) => el.textContent);
    expect(nicks()[0]).toBe('@me');
    expect(nicks().length).toBeLessThan(100);
    const scroller = list.querySelector<HTMLElement>('.members-scroll')!;
    scroller.scrollTop = 5000 * 46;
    scroller.dispatchEvent(new Event('scroll'));
    expect(nicks().at(-1)).toBe('user999');
    const search = list.querySelector<HTMLInputElement>('input[type=search]')!;
    search.value = 'user4321';
    search.dispatchEvent(new Event('input'));
    expect(nicks()).toEqual(['user4321']);
    list.querySelector<HTMLButtonElement>('.member')?.click();
    expect(open).toHaveBeenCalledWith('user4321', c);
    expect(list.querySelector('h2')?.textContent).toBe('Members (5000)');
    scope.dispose();
    list.remove();
  });
});

describe('the list of channels', () => {
  const network = (formed: number) => (msg: Message) => {
    if (msg.command === 'LUSERS') return [`:srv 254 me ${formed} :channels formed`];
    if (msg.command !== 'LIST') return undefined;
    const all: [string, number, string][] = [['#rust', 40, 'All about crabs'], ['#cats', 7, 'Pictures'], ['#quiet', 1, '']];
    const [filter = ''] = msg.params;
    const found = all.filter(([name, people]) => (filter.startsWith('>') ? people > Number(filter.slice(1)) : name.includes(filter.replaceAll('*', ''))));
    return [':srv 321 me Channel :Users Name', ...found.map(([name, people, topic]) => `:srv 322 me ${name} ${people} :${topic}`), ':srv 323 me :End'];
  };
  const entries = () => [...document.querySelectorAll('.channel-entry strong')].map((el) => el.textContent);
  const type = (text: string) => {
    const input = document.querySelector<HTMLInputElement>('.channels input')!;
    input.value = text;
    input.dispatchEvent(new Event('input'));
  };

  it('is searched by name and topic, and a click joins', async () => {
    const { chat, sent } = inChannel('', network(3));
    const scope = new Scope();
    openChannels(chat, scope);
    await settled();
    await settled();
    expect(entries()).toEqual(['#rust', '#cats', '#quiet']);
    type('crab');
    expect(entries()).toEqual(['#rust']);
    document.querySelector<HTMLButtonElement>('.channel-entry')?.click();
    expect(sent.at(-1)).toBe('JOIN #rust');
    scope.dispose();
  });

  it('is searched by the server on a large network', async () => {
    const { chat, sent } = inChannel('', network(20_000));
    const scope = new Scope();
    openChannels(chat, scope);
    await settled();
    await settled();
    expect(entries()).toEqual(['#rust']);
    type('cat');
    await vi.waitFor(() => expect(entries()).toEqual(['#cats']));
    expect(plain(sent).filter((l) => l.startsWith('LIST'))).toEqual(['LIST >10', 'LIST *cat*']);
    scope.dispose();
  });

  it('opens with /list', () => {
    const { chat, c } = inChannel();
    const channels = vi.fn();
    command(chat, c, 'list rust', { channels });
    expect(channels).toHaveBeenCalledWith('rust');
  });
});

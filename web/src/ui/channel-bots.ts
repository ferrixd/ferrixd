/** The bots of a channel: who may have one here, and asking for one. */

import { type BotVerb, type ChannelBot, changeBot, channelBots } from '../channelbots';
import { t } from '../i18n';
import type { Buffer, Chat } from '../state';
import { openSheet } from './dialog';
import { type Scope, h } from './dom';

/** What can be done with a bot, by an operator of the channel and by others. */
function actions(bot: ChannelBot, operates: boolean): BotVerb[] {
  if (!operates) return bot.state === 'offered' ? ['ASK'] : [];
  if (bot.state === 'present') return ['DEL'];
  return bot.state === 'requested' ? ['ADD', 'DENY'] : ['ADD'];
}

/** The list, with a button for each thing to do. Hidden while there is
 * nothing in it, unless `always`. */
export function botSection(chat: Chat, buffer: Buffer, scope: Scope, always = false): HTMLElement {
  const list = h('ul', { class: 'bot-list', 'aria-labelledby': 'channel-bots' });
  const status = h('p', { class: 'muted small', role: 'status' });
  const why = h('input', { id: 'channel-bot-why', maxlength: 200, autocomplete: 'off' });
  const whyField = h('div', { class: 'field' }, h('label', { for: why.id }, t('channelBots.why')), why);
  const section = h('section', { 'aria-labelledby': 'channel-bots' }, h('h3', { id: 'channel-bots' }, t('channelBots.heading')), status, list, whyField);

  const entry = (bot: ChannelBot, operates: boolean) => {
    const state = bot.by && bot.by !== '*' ? t('channelBots.requestedBy', { by: bot.by }) : t(`channelBots.state_${bot.state}`);
    const buttons = actions(bot, operates).map((verb) => {
      const label = t(`channelBots.do_${verb}`);
      return h('button', { type: 'button', 'aria-label': `${label}: ${bot.nick}`, onclick: () => {
        changeBot(chat, buffer, verb, bot.nick, verb === 'ASK' ? why.value.trim() : '');
      } }, label);
    });
    const about = [state, bot.text].filter(Boolean).join(' · ');
    return h('li', {}, h('span', { class: 'ban-text' }, h('strong', {}, bot.nick), h('span', { class: 'muted small' }, about)), h('span', { class: 'row' }, ...buttons));
  };

  let open = true;
  scope.onCleanup(() => (open = false));
  const refresh = async () => {
    const bots = await channelBots(chat, buffer);
    if (!open) return;
    const operates = chat.operates(buffer);
    list.replaceChildren(...bots.map((bot) => entry(bot, operates)));
    section.hidden = !bots.length && !always;
    whyField.hidden = operates || !bots.some((bot) => bot.state === 'offered');
    status.textContent = bots.length ? '' : t('channelBots.none');
  };
  section.hidden = !always;
  whyField.hidden = true;
  status.textContent = t('channels.loading');
  scope.effect(() => {
    void chat.botNews.value;
    void refresh();
  });
  return section;
}

/** The list alone, for everybody in the channel. */
export function openBots(chat: Chat, buffer: Buffer, owner: Scope): void {
  openSheet(t('channel.heading', { channel: buffer.name.peek() }), 'channel-settings', ({ scope }) => [botSection(chat, buffer, scope, true)], owner);
}

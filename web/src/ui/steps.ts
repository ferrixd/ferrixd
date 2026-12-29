/** The steps of a bot at work, folded under the message that started them. */

import type { Signal } from '@bquery/bquery/reactive';

import { type Action, MAX_INPUT, type Step, type Workflow, isOver } from '../bottools';
import { t } from '../i18n';
import type { Buffer, Chat, Line } from '../state';
import { Scope, h, icon } from './dom';

/** Which ones a reader unfolded or folded: their rows are made anew. */
const folds = new WeakMap<Signal<Workflow>, boolean>();

export function stepsOf(scope: Scope, chat: Chat, buffer: Buffer, line: Line): HTMLElement {
  const all = h('div', { class: 'workflows' });
  const shown = new Map<string, { el: HTMLElement; own: Scope }>();
  scope.onCleanup(() => shown.forEach(({ own }) => own.dispose()));
  scope.effect(() => {
    const flows = chat.work.of(chat.key(buffer.name.peek()), [line.msgid, line.call, line.work]);
    for (const flow of flows) {
      const { key } = flow.peek();
      if (shown.has(key)) continue;
      const own = new Scope();
      shown.set(key, { el: workflow(own, chat, buffer, line, flow), own });
    }
    // Only the newest workflows are kept.
    const keys = new Set(flows.map((f) => f.peek().key));
    for (const [key, { own }] of shown) {
      if (keys.has(key)) continue;
      own.dispose();
      shown.delete(key);
    }
    all.replaceChildren(...flows.map((f) => shown.get(f.peek().key)!.el));
    all.hidden = !flows.length;
  });
  return all;
}

/** The name of a workflow, how many steps it has, and how far it is. */
function aboutText(w: Workflow, waits: boolean): string {
  const count = w.steps.length;
  const steps = count ? t(count === 1 ? 'steps.one' : 'steps.count', { count }) : '';
  const state = w.by ? t('steps.cancelledBy', { nick: w.by }) : t(`steps.state.${w.state}`);
  return [w.name, steps, waits ? t('steps.waits') : state].filter(Boolean).join(' · ');
}

function workflow(scope: Scope, chat: Chat, buffer: Buffer, line: Line, flow: Signal<Workflow>): HTMLElement {
  const { nick, marked, id, interactive } = flow.peek();
  const tell = (action: Action, target: string, content?: string): boolean => {
    const sent = chat.work.tell(flow.peek(), action, target, content);
    if (!sent) chat.toast(t('chat.notSent'), 'error');
    return sent;
  };
  // (Only a text says something; the buttons name a step.)
  const kept = () => chat.keptFromBots(buffer.name.peek());
  const name = h('strong', {}, nick);
  const about = h('span', { class: 'steps-about' });
  const list = h('ol', { class: 'steps' });
  const stop = h('button', { type: 'button', class: 'small', onclick: () => tell('cancel', id) }, icon('stop'), t('steps.cancel'));
  const field = h('input', { type: 'text', maxlength: String(MAX_INPUT), 'aria-label': t('steps.input', { nick }), placeholder: t('steps.input', { nick }) }) as HTMLInputElement;
  const input = h('form', { class: 'steps-input', onsubmit: (e: Event) => {
    e.preventDefault();
    const text = field.value.trim();
    // What is not sent stays in the field.
    if (new TextEncoder().encode(text).length > MAX_INPUT) chat.toast(t('steps.tooLong'), 'error');
    else if (text && kept()) chat.toast(kept()!, 'error');
    else if (text && tell('input', id, text)) field.value = '';
  } }, field, h('button', { type: 'submit', class: 'small' }, t('chat.send')));
  const details = h(
    'details',
    { class: 'workflow' },
    h('summary', {}, icon('gear'), name, ' ', about),
    marked ? null : h('p', { class: 'muted small' }, t('steps.unmarked', { nick })),
    list,
    h('div', { class: 'steps-controls' }, stop, input),
  ) as HTMLDetailsElement;
  details.addEventListener('toggle', () => folds.set(flow, details.open));

  const rows = new Map<string, { of: Step; mayTell: boolean; el: HTMLElement }>();
  const row = (step: Step, mayTell: boolean): HTMLElement => {
    const old = rows.get(step.id);
    if (old?.of === step && old.mayTell === mayTell) return old.el;
    const el = stepRow(step, mayTell && step.state === 'pending-approval' ? (action) => tell(action, step.id) : null);
    rows.set(step.id, { of: step, mayTell, el });
    return el;
  };
  let asked = false;
  scope.effect(() => {
    const w = flow.value;
    const over = isOver(w.state);
    name.textContent = w.nick;
    // (What a bot does by default: it obeys who asked, and operators.)
    const asker = buffer.kind === 'query' || (line.self && !line.work);
    const mayTell = !over && (asker || chat.operates(buffer));
    const waits = !over && w.steps.some((s) => s.state === 'pending-approval');
    about.textContent = aboutText(w, waits);
    details.className = `workflow ${waits ? 'waits' : w.state}`;
    list.replaceChildren(...w.steps.map((s) => row(s, mayTell)));
    stop.hidden = !mayTell || !interactive;
    input.hidden = over || !asker || !interactive;
    // A question is not hidden from those who can answer it.
    if (waits && mayTell && !asked) details.open = asked = true;
    else if (!asked) details.open = folds.get(flow) ?? false;
  });
  return details;
}

function stepRow(step: Step, tell: ((action: Action) => void) | null): HTMLElement {
  const signs = { complete: 'check', failed: 'alert', cancelled: 'close', 'pending-approval': 'hand', start: 'clock', running: 'clock' } as const;
  const state = step.by ? t('steps.cancelledBy', { nick: step.by }) : t(`steps.step.${step.state}`);
  return h(
    'li',
    { class: `work-step ${step.state}` },
    h('span', { class: 'step-sign', title: state }, icon(signs[step.state])),
    h(
      'div',
      { class: 'step-body' },
      h('div', { class: 'step-head' }, h('span', {}, t(`steps.type.${step.type}`)), step.tool ? h('code', {}, step.tool) : null, step.label ? h('span', {}, step.label) : null, h('span', { class: 'muted' }, state)),
      step.content ? h('pre', { tabindex: '0' }, step.content) : null,
      step.truncated ? h('p', { class: 'muted small' }, t('steps.truncated')) : null,
      tell
        ? h(
            'div',
            { class: 'steps-controls', role: 'group', 'aria-label': t('steps.waits') },
            h('button', { type: 'button', class: 'primary small', onclick: () => tell('approve') }, t('steps.approve')),
            h('button', { type: 'button', class: 'small', onclick: () => tell('reject') }, t('steps.reject')),
          )
        : null,
    ),
  );
}

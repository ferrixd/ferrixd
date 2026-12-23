/** The keyboard shortcuts, and the dialog that lists them (Ctrl+/). */

import { t } from '../i18n';
import { openSheet } from './dialog';
import { type Scope, h } from './dom';

const MAC = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform ?? '');

/** The modifier's name on this system's keyboards. */
const NAMES: Record<string, string> = MAC ? { Ctrl: '⌘', Alt: '⌥', Shift: '⇧' } : {};

const GROUPS: { id: string; keys: [string, string][] }[] = [
  {
    id: 'navigation',
    keys: [
      ['Ctrl+K', 'switcher'],
      ['Ctrl+Shift+F', 'search'],
      ['Alt+↑ / Alt+↓', 'buffers'],
      ['Alt+Shift+↑ / Alt+Shift+↓', 'unread'],
      ['Ctrl+,', 'settings'],
      ['Ctrl+/', 'help'],
      ['Escape', 'close'],
    ],
  },
  {
    id: 'messages',
    keys: [
      ['Enter', 'send'],
      ['Shift+Enter', 'newline'],
      ['Tab', 'complete'],
      ['↑ / ↓', 'rows'],
      ['Home / End', 'ends'],
    ],
  },
  {
    id: 'calls',
    keys: [
      ['Alt+M', 'mic'],
      ['Alt+V', 'camera'],
      ['Alt+S', 'screen'],
      ['Alt+H', 'hand'],
      ['Alt+F', 'fullscreen'],
      ['Alt+P', 'people'],
    ],
  },
];

function keys(combination: string): Node[] {
  return combination.split(' / ').flatMap((one, i) => [
    ...(i ? [document.createTextNode(' / ')] : []),
    h('kbd', {}, one.split('+').map((k) => NAMES[k] ?? k).join(MAC ? '' : '+')),
  ]);
}

export function openShortcuts(owner?: Scope): void {
  openSheet(
    t('shortcuts.heading'),
    'shortcuts',
    () => GROUPS.map((group) =>
      h(
        'section',
        {},
        h('h3', {}, t(`shortcuts.${group.id}.heading`)),
        h('dl', {}, ...group.keys.map(([combination, what]) => h('div', {}, h('dt', {}, ...keys(combination)), h('dd', {}, t(`shortcuts.${group.id}.${what}`))))),
      ),
    ),
    owner,
  );
}

/** Whether the command key of this system is held (Ctrl, or ⌘ on a Mac). */
export function commandKey(e: KeyboardEvent): boolean {
  return MAC ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
}

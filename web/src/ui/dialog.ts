/**
 * Modal sheets: a native `<dialog>` (the browser keeps the focus inside,
 * closes it on Escape and gives the focus back), closed by a click beside
 * it, with a scope that ends with it.
 */

import { t } from '../i18n';
import { Scope, h, icon } from './dom';

export interface Sheet {
  dialog: HTMLDialogElement;
  scope: Scope;
  close: () => void;
}

let sheets = 0;

/** Open a sheet titled `title`; `build` fills it. `owner` closes it when the
 * view it belongs to is torn down. */
export function openSheet(title: string, cls: string, build: (sheet: Sheet) => (Node | null)[], owner?: Scope): Sheet {
  const id = `sheet-${++sheets}`;
  const dialog = h('dialog', { class: `sheet ${cls}`, 'aria-labelledby': id });
  const scope = new Scope();
  const close = () => {
    dialog.close();
    // The event comes later: whoever opens another one until then has one
    // sheet, not two. (It still comes, and ends the rest.)
    dialog.remove();
  };
  const sheet: Sheet = { dialog, scope, close };
  const card = h(
    'div',
    { class: 'card sheet-card' },
    h('header', { class: 'sheet-head' }, h('h2', { id }, title), h('button', { type: 'button', class: 'icon-button', 'aria-label': t('nav.close'), title: t('nav.close'), onclick: close }, icon('close'))),
    ...build(sheet),
  );
  dialog.append(card);
  // The dialog itself is only hit beside its card.
  dialog.addEventListener('click', (e) => {
    if (e.target === dialog) close();
  });
  const release = owner?.onCleanup(close);
  dialog.addEventListener('close', () => {
    release?.();
    scope.dispose();
    dialog.remove();
  });
  document.body.append(dialog);
  dialog.showModal();
  return sheet;
}

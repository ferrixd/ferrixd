/**
 * A text field that filters a list of options (the ARIA combobox pattern):
 * the focus stays in the field, the arrow keys move the choice, Enter takes
 * it. Used by the conversation switcher and the settings search.
 */

import { h } from './dom';

export interface Option {
  id: string;
  /** The row's content. */
  content: Node[];
  pick: () => void;
}

export interface OptionList {
  list: HTMLElement;
  show: (options: Option[]) => void;
}

export function optionList(input: HTMLInputElement, id: string, label: string): OptionList {
  const list = h('ul', { class: 'options', id, role: 'listbox', 'aria-label': label });
  let options: Option[] = [];
  let current = 0;
  input.setAttribute('role', 'combobox');
  input.setAttribute('aria-controls', id);
  input.setAttribute('aria-autocomplete', 'list');
  input.setAttribute('aria-expanded', 'false');
  const mark = () => {
    [...list.children].forEach((row, i) => {
      row.setAttribute('aria-selected', String(i === current));
      if (i === current && typeof row.scrollIntoView === 'function') row.scrollIntoView({ block: 'nearest' });
    });
    const row = list.children[current];
    if (row) input.setAttribute('aria-activedescendant', row.id);
    else input.removeAttribute('aria-activedescendant');
  };
  const show = (next: Option[]) => {
    options = next;
    current = 0;
    list.replaceChildren(
      ...next.map((option, i) =>
        h('li', { role: 'option', id: `${id}-${i}`, class: 'option', onclick: () => option.pick(), onpointermove: () => {
          if (current === i) return;
          current = i;
          mark();
        } }, ...option.content),
      ),
    );
    input.setAttribute('aria-expanded', String(next.length > 0));
    mark();
  };
  input.addEventListener('keydown', (e) => {
    if (e.isComposing) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (options.length) current = (current + (e.key === 'ArrowDown' ? 1 : options.length - 1)) % options.length;
      mark();
    } else if (e.key === 'Enter' && options[current]) {
      e.preventDefault();
      options[current]?.pick();
    }
  });
  return { list, show };
}

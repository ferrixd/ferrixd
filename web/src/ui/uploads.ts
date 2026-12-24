/**
 * Files on their way to the server, above the text field of the
 * conversation they are for: each with its own progress, and to be
 * cancelled, or tried again when it failed.
 */

import { signal } from '@bquery/bquery/reactive';

import { t } from '../i18n';
import type { Buffer } from '../state';
import { UploadCancelled, type UploadTarget, UploadError, upload } from '../upload';
import { type Scope, h, icon } from './dom';

interface Upload {
  file: Blob;
  name: string;
  /** Sends the link once the file is there. */
  done: (url: string) => void;
  /** The part that has been sent; null while the file is encrypted. */
  part: number | null;
  error: string | null;
  stop: AbortController;
}

/** What is under way in each conversation, also while another is shown. */
const all = new WeakMap<Buffer, ReturnType<typeof signal<Upload[]>>>();
let count = 0;

/** Whether a file is still on its way, or failed and could be sent again. */
export const uploading = (): boolean => count > 0;

function uploadsOf(buffer: Buffer): ReturnType<typeof signal<Upload[]>> {
  let list = all.get(buffer);
  if (!list) all.set(buffer, (list = signal<Upload[]>([])));
  return list;
}

/** Send `file` to `target`, and its link on with `done`. */
export function startUpload(buffer: Buffer, target: () => UploadTarget | null, file: Blob, name: string, done: (url: string) => void): void {
  const item: Upload = { file, name, done, part: null, error: null, stop: new AbortController() };
  const list = uploadsOf(buffer);
  list.value = [...list.peek(), item];
  count += 1;
  void run(buffer, target, item);
}

async function run(buffer: Buffer, target: () => UploadTarget | null, item: Upload): Promise<void> {
  const list = uploadsOf(buffer);
  const changed = () => (list.value = [...list.peek()]);
  item.part = null;
  item.error = null;
  item.stop = new AbortController();
  changed();
  const to = target();
  try {
    if (!to) throw new UploadError(0, t('uploads.notNow'));
    const url = await upload(to.endpoint, to.auth, item.file, item.name, {
      signal: item.stop.signal,
      progress: (part) => {
        item.part = part;
        changed();
      },
    });
    remove(buffer, item);
    item.done(url);
  } catch (err) {
    if (err instanceof UploadCancelled) remove(buffer, item);
    else {
      item.error = err instanceof Error ? err.message : String(err);
      changed();
    }
  }
}

function remove(buffer: Buffer, item: Upload): void {
  const list = uploadsOf(buffer);
  if (!list.peek().includes(item)) return;
  list.value = list.peek().filter((i) => i !== item);
  count -= 1;
}

/** The list of what is under way in `buffer`. */
export function uploadList(scope: Scope, buffer: Buffer, target: () => UploadTarget | null): HTMLElement {
  const list = h('ul', { class: 'uploads', 'aria-label': t('uploads.list') });
  const rows = new Map<Upload, { el: HTMLElement; paint: () => void }>();

  const row = (item: Upload) => {
    const bar = h('progress', { max: 1, 'aria-label': item.name });
    const text = h('span', { class: 'upload-text' });
    // Said once when it fails; the percentages are not read out.
    const error = h('span', { class: 'error-text', role: 'alert' });
    const retry = h('button', { type: 'button', class: 'link', onclick: () => void run(buffer, target, item) }, t('uploads.retry'));
    const discard = h('button', { type: 'button', class: 'link', onclick: () => remove(buffer, item) }, t('uploads.discard'));
    const label = t('uploads.cancel', { name: item.name });
    const cancel = h('button', { type: 'button', class: 'icon-button', title: label, 'aria-label': label, onclick: () => {
      item.stop.abort();
      cancel.disabled = true;
    } }, icon('close'));
    const paint = () => {
      const failed = item.error !== null;
      text.textContent = failed ? item.name : item.part === null ? t('uploads.preparing', { name: item.name }) : t('uploads.percent', { name: item.name, percent: Math.floor(item.part * 100) });
      if (item.part === null) bar.removeAttribute('value');
      else bar.value = item.part;
      if (error.textContent !== (item.error ?? '')) error.textContent = item.error ?? '';
      bar.hidden = cancel.hidden = failed;
      error.hidden = retry.hidden = discard.hidden = !failed;
      cancel.disabled = item.stop.signal.aborted;
    };
    return { el: h('li', { class: 'upload' }, text, bar, error, retry, discard, cancel), paint };
  };

  scope.effect(() => {
    const items = uploadsOf(buffer).value;
    list.hidden = !items.length;
    for (const [item, { el }] of rows) {
      if (items.includes(item)) continue;
      el.remove();
      rows.delete(item);
    }
    for (const item of items) {
      let shown = rows.get(item);
      if (!shown) {
        rows.set(item, (shown = row(item)));
        list.append(shown.el);
      }
      shown.paint();
    }
  });
  return list;
}

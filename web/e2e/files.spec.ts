import { readFileSync } from 'node:fs';

import { connect, expect, open, register, test, unique } from './fixtures.ts';

const TEXT = 'Ferrixd end-to-end test file\n'.repeat(200);

test('uploads a file and downloads the same bytes', async ({ page, server, irc, browser }) => {
  const channel = `#${unique('files')}`;
  await irc(unique('bob'), channel);
  await register(page, server, unique('ann'), 'correct horse battery staple');
  await open(page, channel);
  await page.locator('input[type=file]').setInputFiles({ name: 'notes.txt', mimeType: 'text/plain', buffer: Buffer.from(TEXT) });
  await expect(page.locator('.line a[href*="/files/"]')).toBeVisible();

  // Somebody else gets the message and the file.
  const other = await (await browser.newContext()).newPage();
  await connect(other, server, unique('cleo'));
  await open(other, channel);
  const link = other.locator('.line a[href*="/files/"]').first();
  await expect(link).toBeVisible();
  // What the server holds is encrypted; the key is in the link's fragment.
  const href = (await link.getAttribute('href'))!;
  const id = /\/files\/([^/]+)/.exec(href)![1]!;
  const stored = await other.request.get(new URL(`/files/${id}`, server.url).href);
  expect((await stored.body()).includes('end-to-end test file')).toBe(false);
  const download = other.waitForEvent('download');
  await other.locator('.line').getByRole('button', { name: 'Decrypt and download file' }).click();
  const file = await download;
  expect(file.suggestedFilename()).toBe('notes.txt');
  expect(readFileSync(await file.path(), 'utf8')).toBe(TEXT);
  await other.context().close();
});

test('a file dropped on the conversation is attached', async ({ page, server }) => {
  const channel = `#${unique('drop')}`;
  await register(page, server, unique('ann'), 'correct horse battery staple');
  await open(page, channel);
  const data = await page.evaluateHandle((text) => {
    const transfer = new DataTransfer();
    transfer.items.add(new File([text], 'dropped.txt', { type: 'text/plain' }));
    return transfer;
  }, readFileSync(import.meta.filename, 'utf8').slice(0, 500));
  await page.locator('.pane').dispatchEvent('drop', { dataTransfer: data });
  await expect(page.locator('.pane')).toContainText('Decrypt and download file');
});

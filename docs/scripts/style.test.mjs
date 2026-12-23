import assert from 'node:assert/strict';
import { test } from 'node:test';

import { check } from './style.mjs';

const messages = (source) => check(source).map(({ line, message }) => `${line} ${message.split(' (')[0]}`);

test('a good page has no problems', () => {
  assert.deepEqual(messages('---\nmaturity: beta\n---\n\n# Title\n\nSee [TLS](/guide/tls) and `websocket`.\n\n## Part\n\n```sh\n# not a heading:\n```\n\n| A | B |\n| --- | --- |\n| | 1 |\n'), []);
});

test('structure: one title, no skipped level, no bare block', () => {
  assert.deepEqual(messages('# One\n\n### Three\n\n# Two\n'), ['3 heading level 3 follows level 1', '1 2 titles']);
  assert.deepEqual(messages('# One\n\n```\nx\n```\n'), ['3 a code block names its language']);
  assert.deepEqual(messages('# One\n\n```sh\nx\n'), ['5 a code block is not closed']);
});

test('accessibility: table headers, image texts, link texts', () => {
  assert.deepEqual(messages('# One\n\n| | B |\n| --- | --- |\n| a | b |\n'), ['3 a column of a table needs a header']);
  assert.deepEqual(messages('# One\n\n![](x.png)\n\nClick [here](/x).\n'), ['3 an image needs a text that says what it shows', '5 the text of a link says where it leads']);
});

test('a drawing fits', () => {
  assert.deepEqual(messages(`# One\n\n::: diagram What\n\n\`\`\`text\n${'─'.repeat(81)}\n\`\`\`\n\n:::\n`), ['6 a drawing is at most 80 characters wide']);
});

test('names, notes and labels', () => {
  assert.deepEqual(messages('# One\n\nFerrixd uses Websockets, see https://github.com/x/websocket.\n'), ['3 “Ferrixd” is written “ferrixd”', '3 “Websockets” is written “WebSocket”']);
  assert.deepEqual(messages('---\nmaturity: good\n---\n# One\n\n::: caution\n:::\n'), ['2 maturity: good', '6 ::: caution']);
});

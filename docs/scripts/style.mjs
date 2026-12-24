/**
 * The rules of the style guide (docs/internals/docs-style.md) that a program
 * can check. Pure function; `check-style.mjs` runs it. Tests: style.test.mjs.
 */

/** Spelling of names, as a wrong form → the right one. Not applied to code. */
const TERMS = [
  [/\bFerrixd\b|\bFerriXD\b/, 'ferrixd'],
  [/\bIRC(?:v3|V3)\b(?<!IRCv3)|\bircv3\b(?![./-])/, 'IRCv3'],
  [/\bGithub\b/, 'GitHub'],
  [/\bJavascript\b/, 'JavaScript'],
  [/\bTypescript\b/, 'TypeScript'],
  [/\b(?:Websocket|websocket)s?\b/, 'WebSocket'],
  [/\bWebassembly\b/, 'WebAssembly'],
  [/\bsqlite\b/, 'SQLite'],
  [/\bcan not\b/, 'cannot'],
];
const MATURITY = ['stable', 'beta', 'experimental', 'deprecated', 'planned'];
const NOTES = ['info', 'tip', 'warning', 'danger', 'details', 'code-group', 'diagram'];

/** The front matter's fields that are checked, and where the text begins. */
function frontMatter(lines) {
  if (lines[0] !== '---') return { start: 0 };
  const start = lines.indexOf('---', 1) + 1;
  const front = lines.slice(1, start - 1).join('\n');
  return { start, home: /^layout: home$/m.test(front), maturity: /^maturity: *(\S+)/m.exec(front)?.[1] };
}

/** What a reader sees of a line: no code, addresses, tags or anchors. */
function visible(line) {
  let text = line.replace(/`[^`]*`/g, '').replace(/\]\([^)]*\)/g, ']').replace(/https?:\/\/\S+/g, '');
  // Until nothing changes: what is left of nested tags can be a tag again.
  let before;
  do {
    before = text;
    text = text.replace(/<[^>]*>/g, '');
  } while (text !== before);
  return text.replace(/\{#[^}]*\}/g, '');
}

function* inHeading(line, level) {
  const heading = /^(#{1,6}) +(.*)$/.exec(line);
  if (!heading) return;
  if (heading[1].length > level + 1) yield `heading level ${heading[1].length} follows level ${level}`;
  if (/[.:]$/.test(heading[2])) yield 'a heading does not end with punctuation';
}

function* inText(line, next) {
  const note = /^:::\s*([\w-]+)/.exec(line)?.[1];
  if (note && !NOTES.includes(note)) yield `::: ${note} (one of ${NOTES.join(', ')})`;
  if (/!\[\s*\]\(/.test(line)) yield 'an image needs a text that says what it shows';
  const header = line.startsWith('|') && /^\|(?: *:?-+:? *\|)+ *$/.test(next);
  if (header && /\| *(?=\|)/.test(line)) yield 'a column of a table needs a header';

  const prose = visible(line);
  if (/\[(?:here|click here|this link|link)\]/i.test(prose)) yield 'the text of a link says where it leads';
  for (const [wrong, right] of TERMS) {
    const found = wrong.exec(prose);
    if (found) yield `“${found[0]}” is written “${right}”`;
  }
}

/** Split a page into its text lines and the problems of its code blocks. */
function blocks(lines, start, at) {
  const text = [];
  let fence = null;
  let drawing = false;
  for (let i = start; i < lines.length; i += 1) {
    const mark = /^\s*(`{3,}|~{3,})\s*(.*)$/.exec(lines[i]);
    if (fence) {
      if (mark && !mark[2] && mark[1].startsWith(fence)) fence = null;
      else if (drawing && [...lines[i]].length > 80) at(i, 'a drawing is at most 80 characters wide');
    } else if (mark) {
      fence = mark[1];
      if (!mark[2]) at(i, 'a code block names its language (`text` if it has none)');
    } else {
      if (lines[i].startsWith(':::')) drawing = /^:::\s*diagram\b/.test(lines[i]);
      text.push(i);
    }
  }
  if (fence) at(lines.length - 1, 'a code block is not closed');
  return text;
}

/** The problems of one page: `[{ line, message }]`. */
export function check(source) {
  const problems = [];
  const at = (line, message) => problems.push({ line: line + 1, message });
  const lines = source.split('\n');
  const { start, home, maturity } = frontMatter(lines);
  if (home) return problems;
  if (maturity && !MATURITY.includes(maturity)) at(1, `maturity: ${maturity} (one of ${MATURITY.join(', ')})`);

  let level = 0;
  let titles = 0;
  for (const i of blocks(lines, start, at)) {
    for (const message of [...inHeading(lines[i], level), ...inText(lines[i], lines[i + 1] ?? '')]) at(i, message);
    level = /^(#{1,6}) /.exec(lines[i])?.[1].length ?? level;
    if (lines[i].startsWith('# ')) titles += 1;
  }
  if (titles !== 1) at(start, `${titles} titles (a page has one \`#\` heading)`);
  return problems;
}

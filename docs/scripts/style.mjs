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

/** The problems of one page: `[{ line, message }]`. */
export function check(source) {
  const problems = [];
  const at = (line, message) => problems.push({ line: line + 1, message });
  const lines = source.split('\n');
  let start = 0;
  if (lines[0] === '---') {
    start = lines.indexOf('---', 1) + 1;
    const front = lines.slice(1, start - 1).join('\n');
    if (/^layout: home$/m.test(front)) return problems;
    const maturity = /^maturity: *(\S+)/m.exec(front)?.[1];
    if (maturity && !MATURITY.includes(maturity)) at(1, `maturity: ${maturity} (one of ${MATURITY.join(', ')})`);
  }

  let fence = null;
  let drawing = false;
  let level = 0;
  let titles = 0;
  for (let i = start; i < lines.length; i += 1) {
    const line = lines[i];
    const mark = /^\s*(`{3,}|~{3,})\s*(.*)$/.exec(line);
    if (fence) {
      if (mark && !mark[2] && mark[1].startsWith(fence)) fence = null;
      else if (drawing && [...line].length > 80) at(i, 'a drawing is at most 80 characters wide');
      continue;
    }
    if (mark) {
      fence = mark[1];
      if (!mark[2]) at(i, 'a code block names its language (`text` if it has none)');
      continue;
    }

    const heading = /^(#{1,6}) +(.*)$/.exec(line);
    if (heading) {
      const depth = heading[1].length;
      if (depth === 1) titles += 1;
      if (depth > level + 1) at(i, `heading level ${depth} follows level ${level}`);
      if (/[.:]$/.test(heading[2])) at(i, 'a heading does not end with punctuation');
      level = depth;
    }

    const note = /^:::\s*([\w-]+)/.exec(line)?.[1];
    if (/^:::/.test(line)) drawing = note === 'diagram';
    if (note && !NOTES.includes(note)) at(i, `::: ${note} (one of ${NOTES.join(', ')})`);
    if (/!\[\s*\]\(/.test(line)) at(i, 'an image needs a text that says what it shows');
    if (/^\|/.test(line) && /^\|(?: *:?-+:? *\|)+ *$/.test(lines[i + 1] ?? '') && /\| *(?=\|)/.test(line)) at(i, 'a column of a table needs a header');

    const prose = line.replace(/`[^`]*`/g, '').replace(/\]\([^)]*\)/g, ']').replace(/https?:\/\/\S+/g, '').replace(/<[^>]*>/g, '').replace(/\{#[^}]*\}/g, '');
    if (/\[(?:here|click here|this link|link)\]/i.test(prose)) at(i, 'the text of a link says where it leads');
    for (const [wrong, right] of TERMS) {
      const found = wrong.exec(prose);
      if (found && found[0] !== right) at(i, `“${found[0]}” is written “${right}”`);
    }
  }
  if (titles !== 1) at(start, `${titles} titles (a page has one \`#\` heading)`);
  if (fence) at(lines.length - 1, 'a code block is not closed');
  return problems;
}

/**
 * IRC message parsing and serialisation (RFC 1459 framing + IRCv3
 * message-tags). Pure functions, independent of the UI.
 */

export type Tags = Record<string, string>;

export interface Source {
  name: string;
  user?: string;
  host?: string;
}

export interface Message {
  tags: Tags;
  source?: Source;
  command: string;
  params: string[];
}

const TAG_UNESCAPES: Record<string, string> = {
  ':': ';',
  s: ' ',
  '\\': '\\',
  r: '\r',
  n: '\n',
};

/** Unescape an IRCv3 tag value. */
export function unescapeTagValue(value: string): string {
  let out = '';
  for (let i = 0; i < value.length; i++) {
    const c = value[i];
    if (c === '\\') {
      const next = value[i + 1];
      i++;
      if (next === undefined) break;
      out += TAG_UNESCAPES[next] ?? next;
    } else {
      out += c;
    }
  }
  return out;
}

/** Escape an IRCv3 tag value. */
export function escapeTagValue(value: string): string {
  return value.replace(/[\\; \r\n]/g, (c) => {
    switch (c) {
      case '\\':
        return '\\\\';
      case ';':
        return '\\:';
      case ' ':
        return '\\s';
      case '\r':
        return '\\r';
      default:
        return '\\n';
    }
  });
}

/** Parse `nick!user@host` (or a server name). */
export function parseSource(raw: string): Source {
  const bang = raw.indexOf('!');
  const at = raw.indexOf('@');
  if (bang === -1 && at === -1) return { name: raw };
  const name = raw.slice(0, bang !== -1 ? bang : at);
  const source: Source = { name };
  if (bang !== -1) source.user = raw.slice(bang + 1, at !== -1 ? at : undefined);
  if (at !== -1) source.host = raw.slice(at + 1);
  return source;
}

function parseTags(raw: string): Tags {
  const tags: Tags = {};
  for (const part of raw.split(';')) {
    if (!part) continue;
    const eq = part.indexOf('=');
    if (eq === -1) tags[part] = '';
    else tags[part.slice(0, eq)] = unescapeTagValue(part.slice(eq + 1));
  }
  return tags;
}

/** The command and its parameters. */
function parseWords(line: string): string[] {
  const words: string[] = [];
  let rest = line.startsWith(' ') ? line.trimStart() : line;
  while (rest.length > 0) {
    if (rest.startsWith(':') && words.length) {
      words.push(rest.slice(1));
      break;
    }
    const space = rest.indexOf(' ');
    words.push(space === -1 ? rest : rest.slice(0, space));
    rest = space === -1 ? '' : rest.slice(space + 1).trimStart();
  }
  return words;
}

/** Parse one line (without CRLF). Returns `null` for an empty line. */
export function parse(line: string): Message | null {
  let rest = line.replace(/[\r\n]+$/, '');
  /** The first word, without the character that marks it. */
  const prefix = (mark: string): string | null | undefined => {
    if (!rest.startsWith(mark)) return undefined;
    const space = rest.indexOf(' ');
    if (space === -1) return null;
    const word = rest.slice(1, space);
    rest = rest.slice(space + 1).trimStart();
    return word;
  };
  const tags = prefix('@');
  const source = tags === null ? null : prefix(':');
  if (source === null) return null;
  const [command = '', ...params] = parseWords(rest);
  if (!command) return null;
  return { tags: parseTags(tags ?? ''), command: command.toUpperCase(), params, ...(source === undefined ? {} : { source: parseSource(source) }) };
}

/** Serialise a message. The last parameter becomes a trailing one when it
 * needs to be (empty, has spaces, or starts with `:`); such a middle
 * parameter, or a line break anywhere, is refused. */
export function serialize(command: string, params: readonly string[] = [], tags: Tags = {}): string {
  const out: string[] = [];
  const tagParts = Object.entries(tags).map(([k, v]) => (v === '' ? k : `${k}=${escapeTagValue(v)}`));
  if (tagParts.length) out.push(`@${tagParts.join(';')}`);
  out.push(command);
  params.forEach((p, i) => {
    if (/[\r\n\0]/.test(p)) throw new Error('line break in an IRC parameter');
    const last = i === params.length - 1;
    if (last && (p === '' || p.includes(' ') || p.startsWith(':'))) out.push(`:${p}`);
    else if (p.includes(' ') || p === '' || p.startsWith(':')) throw new Error('space or leading colon in a middle IRC parameter');
    else out.push(p);
  });
  return out.join(' ');
}

/** RFC 1459 / ASCII case folding, per the server's CASEMAPPING. */
export function fold(name: string, casemapping = 'rfc1459'): string {
  let out = name.toLowerCase();
  if (casemapping === 'rfc1459' || casemapping === 'rfc1459-strict') {
    out = out.replace(/[[\]\\~]/g, (c) => {
      switch (c) {
        case '[':
          return '{';
        case ']':
          return '}';
        case '\\':
          return '|';
        default:
          return casemapping === 'rfc1459' ? '^' : c;
      }
    });
  }
  return out;
}

/** Parse a `server-time` value to epoch milliseconds. */
export function parseTime(value: string | undefined): number {
  if (!value) return Date.now();
  const t = Date.parse(value);
  return Number.isNaN(t) ? Date.now() : t;
}

/** Format epoch ms as an IRCv3 `server-time` / `timestamp=` value. */
export function formatTime(ms: number): string {
  return new Date(ms).toISOString();
}

/** The message a line replies to: the ratified `+reply`, the draft name
 * older clients still send, or what a bot says it answers. */
export function replyTag(tags: Record<string, string>): string | undefined {
  return tags['+reply'] || tags['+draft/reply'] || tags['+obby.world/invoked-by'] || undefined;
}

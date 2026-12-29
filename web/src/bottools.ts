/**
 * The steps of bots at work (`draft/bot-tools`): what a bot says it is doing,
 * and telling it to stop or to go on.
 *
 * Like the commands of bots (see `botcmds.ts`), all of it is text from a
 * stranger: checked and cut to size here, and only ever shown as text.
 */

import { type Signal, signal } from '@bquery/bquery/reactive';

import { decode, list, plain } from './botcmds';
import type { IrcClient } from './irc/client';
import type { Message } from './irc/message';
import { toBase64 } from './irc/sasl';

export const BOT_TOOLS = 'draft/bot-tools';
const TAG = '+draft/bot-tools';

const MAX_WORKFLOWS = 100;
const MAX_STEPS = 100;
/** Characters of one step's text. */
const MAX_CONTENT = 20_000;
/** Bytes a server takes. */
export const MAX_INPUT = 1000;
/** A bot that says nothing for so long does not work any more. */
const SILENT_MS = 10 * 60 * 1000;

const STATES = ['start', 'reasoning', 'running', 'complete', 'failed', 'cancelled'] as const;
const STEP_STATES = ['start', 'running', 'pending-approval', 'complete', 'failed', 'cancelled'] as const;
const TYPES = ['reasoning', 'tool-call', 'tool-result', 'text'] as const;
export type WorkflowState = (typeof STATES)[number] | 'silent';
export type StepState = (typeof STEP_STATES)[number];
export type Action = 'cancel' | 'approve' | 'reject' | 'input';

export interface Step {
  id: string;
  type: (typeof TYPES)[number];
  state: StepState;
  tool: string;
  label: string;
  content: string;
  truncated: boolean;
  by: string;
}

export interface Workflow {
  key: string;
  id: string;
  nick: string;
  /** Whether the sender is marked as a bot (`+B`). */
  marked: boolean;
  /** The conversation it is in, as a buffer key. */
  place: string;
  /** The message that started it, or the line that stands for it. */
  trigger: string;
  name: string;
  state: WorkflowState;
  interactive: boolean;
  steps: readonly Step[];
  by: string;
}

/** Whether nothing more is to come. */
export const isOver = (state: WorkflowState): boolean => ['complete', 'failed', 'cancelled', 'silent'].includes(state);

const oneOf = <T extends string>(all: readonly T[], v: unknown): T | null => all.find((x) => x === v) ?? null;
const id = (v: unknown): string => (typeof v === 'string' && v.length <= 200 ? v : '');

/** Text of several lines, without what could deceive (see `plain`). */
function text(content: unknown): string {
  if (content === undefined || content === null) return '';
  const all = typeof content === 'string' ? content : JSON.stringify(content, null, 2);
  // eslint-disable-next-line no-control-regex
  return all.replace(/[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u200e\u200f\u2028-\u202e\u2066-\u2069]+/g, ' ');
}

interface Entry {
  flow: Signal<Workflow>;
  timer: ReturnType<typeof setTimeout> | undefined;
  /** Its bot is out of sight: whoever has the nick now is somebody else. */
  lost: boolean;
  /** It is told to me alone, but shown in the channel I called it in. */
  aside: boolean;
}

export class Workflows {
  /** By `Workflow.key`. */
  private readonly all = new Map<string, Entry>();
  private made = 0;
  /** Changes when a workflow comes, goes or moves. */
  private readonly count = signal(0);

  constructor(private readonly client: IrcClient) {}

  /** The workflows that `ids` in `place` started. */
  of(place: string, ids: readonly (string | undefined)[]): Signal<Workflow>[] {
    void this.count.value;
    return [...this.all.values()].map((w) => w.flow).filter((f) => f.peek().place === place && ids.includes(f.peek().trigger));
  }

  /** The workflow `wid` of the bot that is `nick` now, in `place`: another bot,
   * or the same in another conversation, can use the same ID. */
  private find(nick: string, place: string, wid: string, aside: boolean): Entry | undefined {
    return this.by(nick).find(({ flow, aside: told }) => told === aside && flow.peek().place === place && flow.peek().id === wid);
  }

  private by(nick: string): Entry[] {
    const key = this.client.fold(nick);
    return [...this.all.values()].filter(({ flow, lost }) => !lost && this.client.fold(flow.peek().nick) === key);
  }

  /** Where what this message tells me alone belongs: the message that started
   * the workflow, or the place where it is shown already. */
  asideOf(msg: Message): { trigger: string; place: string | undefined } {
    const raw = decode(msg.tags[TAG]);
    const wid = id(raw?.msg === 'step' ? raw.wid : raw?.id);
    const known = this.by(msg.source?.name ?? '').find(({ flow, aside }) => aside && flow.peek().id === wid);
    return { trigger: id(raw?.trigger), place: known?.flow.peek().place };
  }

  /** Take what a message says about a workflow in `place`. A new one for which
   * `stand` finds no message to stand under stands under the ID it returns.
   * Says whether the message had anything of the kind. */
  heard(msg: Message, place: string, stand: (trigger: string) => string, aside = false): boolean {
    if (!(TAG in msg.tags)) return false;
    const nick = msg.source?.name;
    const raw = decode(msg.tags[TAG]);
    if (!nick || !raw) return true;
    if (raw.msg === 'workflow' && id(raw.id)) {
      const state = oneOf(STATES, raw.state);
      const known = this.find(nick, place, id(raw.id), aside);
      if (!state) return true;
      if (known) this.change(known, (w) => ({ ...w, state, name: plain(raw.name) || w.name, by: plain(raw['cancelled-by']) || w.by }));
      // (The end of one that was never seen is no news.)
      else if (!isOver(state)) {
        const flow: Workflow = {
          key: String(++this.made),
          id: id(raw.id),
          nick,
          marked: 'bot' in msg.tags,
          place,
          trigger: stand(id(raw.trigger)),
          name: plain(raw.name),
          state,
          interactive: list(raw.features, 10).includes('interactive'),
          steps: [],
          by: '',
        };
        const entry: Entry = { flow: signal(flow), timer: undefined, lost: false, aside };
        entry.timer = this.silence(entry);
        this.all.set(flow.key, entry);
        const [oldest] = this.all.keys();
        if (this.all.size > MAX_WORKFLOWS && oldest !== undefined) this.drop(oldest);
        this.count.value++;
      }
    } else if (raw.msg === 'step' && id(raw.wid) && id(raw.sid)) {
      const known = this.find(nick, place, id(raw.wid), aside);
      if (known) this.change(known, (w) => withStep(w, raw));
    }
    return true;
  }

  /** The bot `from` is `to` now. */
  renamed(from: string, to: string): void {
    const own = this.by(from);
    // (Who had that nick before went unseen.)
    if (this.client.fold(from) !== this.client.fold(to)) this.gone(to);
    for (const { flow } of own) flow.value = { ...flow.peek(), nick: to };
  }

  /** The bot `nick` is out of sight. */
  gone(nick: string): void {
    for (const entry of this.by(nick)) {
      this.hush(entry);
      entry.lost = true;
    }
  }

  /** The connection is gone: nothing can be told until a bot goes on. */
  reset(): void {
    for (const entry of this.all.values()) this.hush(entry);
  }

  /** The conversation `from` is called `to` now (both as buffer keys). */
  moved(from: string, to: string): void {
    for (const { flow } of this.all.values()) if (flow.peek().place === from) flow.value = { ...flow.peek(), place: to };
    this.count.value++;
  }

  private change(known: Entry, change: (w: Workflow) => Workflow): void {
    const { flow } = known;
    // What is over stays so, but for one that was only silent.
    if (isOver(flow.peek().state) && flow.peek().state !== 'silent') return;
    clearTimeout(known.timer);
    const next = change(flow.peek());
    flow.value = next.state === 'silent' ? { ...next, state: 'running' } : next;
    if (!isOver(flow.peek().state)) known.timer = this.silence(known);
  }

  private hush({ flow, timer }: Entry): void {
    clearTimeout(timer);
    if (!isOver(flow.peek().state)) flow.value = { ...flow.peek(), state: 'silent' };
  }

  private silence(entry: Entry): ReturnType<typeof setTimeout> {
    return setTimeout(() => this.hush(entry), SILENT_MS);
  }

  private drop(key: string): void {
    clearTimeout(this.all.get(key)?.timer);
    this.all.delete(key);
  }

  /** Tell the bot what to do with its workflow, or with a step of it. */
  tell(flow: Workflow, action: Action, target: string, content?: string): boolean {
    if (isOver(flow.state)) return false;
    const value = toBase64(JSON.stringify({ msg: 'action', action, target, ...(content === undefined ? {} : { content }) }));
    return this.client.send('TAGMSG', [flow.nick], { [TAG]: value });
  }
}

function withStep(flow: Workflow, raw: Record<string, unknown>): Workflow {
  const state = oneOf(STEP_STATES, raw.state);
  const type = oneOf(TYPES, raw.type);
  const at = flow.steps.findIndex((s) => s.id === raw.sid);
  if (!state || !type || (at < 0 && flow.steps.length >= MAX_STEPS)) return flow;
  const old = flow.steps[at];
  const { tool = '', label = '', content = '', truncated = false, by = '' }: Partial<Step> = old ?? {};
  const more = text(raw.content);
  // A text goes on where it was; the input of a tool is a whole.
  const whole = typeof raw.content === 'string' ? content + more : more || content;
  const step: Step = {
    id: id(raw.sid),
    type,
    state,
    tool: plain(raw.tool) || tool,
    label: plain(raw.label) || label,
    content: whole.slice(0, MAX_CONTENT),
    truncated: raw.truncated === true || truncated || whole.length > MAX_CONTENT,
    by: plain(raw['cancelled-by']) || by,
  };
  return { ...flow, steps: old ? flow.steps.with(at, step) : [...flow.steps, step] };
}

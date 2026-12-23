import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

import { readableOn } from '../src/ui/profile';

/** The colour tokens of styles.css, checked against WCAG 2.2 AA (1.4.3 text
 * 4.5:1, 1.4.11 controls 3:1) in both themes. */
const css = readFileSync('src/styles.css', 'utf8');

type Rgb = [number, number, number];

function tokens(block: string): Map<string, string> {
  return new Map([...block.matchAll(/(--[\w-]+):\s*([^;]+);/g)].map((m) => [m[1]!, m[2]!.trim()]));
}
const blockAfter = (marker: string) => {
  const at = css.indexOf(marker);
  expect(at, marker).toBeGreaterThanOrEqual(0);
  return css.slice(css.indexOf('{', at) + 1, css.indexOf('}', at));
};
const light = tokens(blockAfter(':root {'));
const darkMedia = tokens(blockAfter(":root:not([data-theme='light'])"));
const darkChosen = tokens(blockAfter(":root[data-theme='dark']"));
const dark = new Map([...light, ...darkChosen]);

function rgb(theme: Map<string, string>, name: string): Rgb {
  const value = theme.get(name) ?? '';
  const hex = /^#([0-9a-f]{6})$/i.exec(value)?.[1];
  if (!hex) throw new Error(`${name} is not a plain colour: ${value}`);
  return [0, 2, 4].map((i) => parseInt(hex.slice(i, i + 2), 16)) as Rgb;
}
/** `over` at `share` (0–1) on `under`, as color-mix(in srgb) draws it. */
const mix = (over: Rgb, under: Rgb, share: number): Rgb => over.map((c, i) => c * share + under[i]! * (1 - share)) as Rgb;
function luminance(color: Rgb): number {
  const [r, g, b] = color.map((c) => {
    const s = c / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  }) as Rgb;
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}
function contrast(a: Rgb, b: Rgb): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x) as [number, number];
  return (hi + 0.05) / (lo + 0.05);
}

const range = (prefix: string, count: number) => Array.from({ length: count }, (_, i) => `${prefix}${i}`);

describe.each([['light', light], ['dark', dark]] as const)('colour contrast, %s theme', (_, theme) => {
  const c = (name: string) => rgb(theme, name);
  const text = (fg: Rgb, bg: Rgb, what: string) => expect(contrast(fg, bg), what).toBeGreaterThanOrEqual(4.5);

  it('text on every surface', () => {
    for (const bg of ['--bg', '--surface', '--surface-2', '--raised', '--accent-soft']) {
      for (const fg of ['--text', '--text-2']) text(c(fg), c(bg), `${fg} on ${bg}`);
    }
    for (const bg of ['--bg', '--surface', '--surface-2']) {
      for (const fg of ['--muted', '--accent', '--link', '--mention']) text(c(fg), c(bg), `${fg} on ${bg}`);
    }
    text(c('--text'), c('--surface-3'), 'badge');
  });

  it('text on filled controls', () => {
    text(c('--accent-text'), c('--accent'), 'primary button');
    text(c('--accent-text'), c('--accent-hover'), 'primary button, hovered');
    text(c('--on-ok'), c('--ok'), 'join and accept');
    text(c('--on-mention'), c('--mention'), 'mention badge');
    text(c('--on-danger'), c('--danger'), 'hang up and decline');
    text(c('--on-danger'), c('--danger-hover'), 'hang up, hovered');
    text(c('--ok'), mix(c('--ok'), c('--surface'), 0.12), 'connected badge');
    text(c('--mention'), mix(c('--mention'), c('--surface'), 0.1), 'disconnected badge');
  });

  it('nick colours, on the message area, a mention and the member list; initials on them', () => {
    for (const name of range('--c', 12)) {
      text(c(name), c('--bg'), `${name} on --bg`);
      text(c(name), c('--surface'), `${name} on --surface`);
      text(c(name), mix(c('--surface-2'), c('--bg'), 0.7), `${name} on a hovered message`);
      text(c(name), mix(c('--mention'), c('--bg'), 0.1), `${name} on a mention`);
      text(c('--on-nick'), c(name), `initials on ${name}`);
    }
  });

  it('mIRC text colours', () => {
    for (const name of range('--m', 16)) text(c(name), c('--bg'), name);
  });

  it('the call view', () => {
    for (const bg of ['--call-bg', '--call-surface', '--call-surface-2']) {
      for (const fg of ['--call-text', '--call-muted', '--call-ok', '--call-warn', '--call-alert', '--call-link']) text(c(fg), c(bg), `${fg} on ${bg}`);
    }
    // A name plate over the brightest picture there can be.
    text(c('--call-text'), mix([0, 0, 0], [255, 255, 255], 0.66), 'name plate');
  });

  it('focus rings and field borders', () => {
    for (const bg of ['--bg', '--surface', '--surface-2']) expect(contrast(c('--focus'), c(bg)), bg).toBeGreaterThanOrEqual(3);
    for (const bg of ['--bg', '--surface']) expect(contrast(c('--field'), c(bg)), `--field on ${bg}`).toBeGreaterThanOrEqual(3);
  });
});

it('defines the same dark theme for the system setting and the chosen one', () => {
  expect(Object.fromEntries(darkMedia)).toEqual(Object.fromEntries(darkChosen));
});

it('keeps initials readable on every avatar colour', () => {
  const rgb = (hex: string) => [1, 3, 5].map((at) => parseInt(hex.slice(at, at + 2), 16)) as unknown as Rgb;
  const steps = ['00', '33', '66', '77', '99', 'cc', 'ff'];
  for (const r of steps) for (const g of steps) for (const b of steps) {
    const bg = `#${r}${g}${b}`;
    expect(contrast(rgb(readableOn(bg)), rgb(bg)), bg).toBeGreaterThanOrEqual(4.5);
  }
});

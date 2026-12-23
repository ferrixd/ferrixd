/**
 * Dates and times in the language of the interface. A formatter is costly to
 * make and the message list formats many, so each is made once.
 */

import { i18n } from './i18n';

const STYLES = {
  time: { hour: '2-digit', minute: '2-digit' },
  day: { weekday: 'long', year: 'numeric', month: 'long', day: 'numeric' },
  date: { year: 'numeric', month: 'short', day: 'numeric' },
  dateTime: { dateStyle: 'medium', timeStyle: 'short' },
} satisfies Record<string, Intl.DateTimeFormatOptions>;

const made = new Map<string, Intl.DateTimeFormat>();

function format(style: keyof typeof STYLES, ms: number): string {
  const language = i18n.$locale.peek();
  // The browser's own variant of that language (en-GB, de-AT), if it is one.
  const locale = navigator.language.startsWith(language) ? navigator.language : language;
  const key = `${locale} ${style}`;
  let formatter = made.get(key);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat(locale, STYLES[style]);
    made.set(key, formatter);
  }
  return formatter.format(ms);
}

export const formatTime = (ms: number): string => format('time', ms);
export const formatDay = (ms: number): string => format('day', ms);
export const formatDate = (ms: number): string => format('date', ms);
export const formatDateTime = (ms: number): string => format('dateTime', ms);

/** The local calendar day of a time, as a number that differs per day. */
export function dayOf(ms: number): number {
  const d = new Date(ms);
  return (d.getFullYear() * 12 + d.getMonth()) * 31 + d.getDate();
}

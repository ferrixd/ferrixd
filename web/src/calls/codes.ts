/** `FAIL TAGMSG` codes that belong to call signalling (reported by the call
 * UI rather than as generic errors). */
export const CALL_FAIL_CODES: ReadonlySet<string> = new Set([
  'INVALID_CALL',
  'CALL_NOT_ALLOWED',
  'CALL_UNAVAILABLE',
  'CALL_ENDED',
  'NO_SUCH_CALL',
  'CALL_LIMIT',
  'RATE_LIMITED',
  'ACCOUNT_REQUIRED',
]);

/** Whether a `FAIL` is about a call: the call UI reports those, not the chat. */
export function isCallFailure(params: readonly string[]): boolean {
  return params[0] === 'CALL' || (params[0] === 'TAGMSG' && CALL_FAIL_CODES.has(params[1] ?? ''));
}

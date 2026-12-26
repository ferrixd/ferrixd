import { signal } from '@bquery/bquery/reactive';
import { describe, expect, it, vi } from 'vitest';

import { appView } from '../src/ui/app';
import { Scope } from '../src/ui/dom';
import { verifyView } from '../src/ui/login';
import { fakeCalls } from './helpers';

describe('verification step', () => {
  it('shows a refused code and lets it be entered again', () => {
    const submit = vi.fn();
    const { view, fail } = verifyView('alice', submit, () => undefined);
    const code = view.querySelector<HTMLInputElement>('#verify-code')!;
    const error = view.querySelector<HTMLElement>('[role=alert]')!;
    code.value = ' 1234 ';
    view.querySelector('form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    expect(submit).toHaveBeenCalledWith('1234');
    expect(error.hidden).toBe(true);
    fail('Invalid code');
    expect(error.hidden).toBe(false);
    expect(error.textContent).toBe('Invalid code');
    // Sending again hides the old refusal.
    view.querySelector('form')!.dispatchEvent(new Event('submit', { cancelable: true }));
    expect(error.hidden).toBe(true);
  });

  it('has no field left when there is no code to come, only the way back', () => {
    const submit = vi.fn();
    const later = vi.fn();
    const { view, undelivered } = verifyView('alice', submit, later);
    document.body.replaceChildren(view);
    undelivered();
    expect(view.querySelector('input')).toBeNull();
    expect(view.querySelector('[role=alert]')!.textContent).toContain('alice was not created');
    const [back, ...more] = view.querySelectorAll('button');
    expect(more).toEqual([]);
    expect(document.activeElement).toBe(back);
    back!.click();
    expect(later).toHaveBeenCalledOnce();
    expect(submit).not.toHaveBeenCalled();
  });

  it('can be left to verify later', () => {
    const later = vi.fn();
    const { view } = verifyView('alice', () => undefined, later);
    view.querySelector<HTMLButtonElement>('button.link')!.click();
    expect(later).toHaveBeenCalledOnce();
  });

  it('offers the screen left for later again until the account is confirmed', () => {
    const { chat, calls } = fakeCalls();
    chat.client.state.value = 'connected';
    const pending = signal<string | null>(null);
    const resume = vi.fn();
    const scope = new Scope();
    document.body.replaceChildren(
      appView(scope, {
        chat,
        calls,
        network: 'Test',
        canUpload: () => false,
        uploadTarget: () => null,
        logout: () => undefined,
        accountOffer: { login: () => undefined, verification: { account: () => pending.value, resume } },
      }),
    );
    const button = document.querySelector<HTMLButtonElement>('.account-card .verify-resume')!;
    expect(button.hidden).toBe(true);
    pending.value = 'alice';
    expect(button.hidden).toBe(false);
    expect(button.textContent).toContain('alice');
    button.click();
    expect(resume).toHaveBeenCalledOnce();
    pending.value = null;
    expect(button.hidden).toBe(true);
    scope.dispose();
  });
});

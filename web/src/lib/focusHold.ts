import { tick } from 'svelte';

/**
 * Keeps the focus through an action or a read that disables its control.
 *
 * A browser takes the focus from a control that is disabled and does not give
 * it back, so whoever works with the keyboard would start at the top of the page
 * after every action. `take` before anything is disabled and `giveBack` when it
 * is over; one that comes too early, with the control still disabled, leaves it to
 * the next. A control that stays disabled, such as the button of a form that was
 * sent and is empty now, hands over to `instead`. Whoever has moved on meanwhile is
 * left where they are.
 */
export function focusHold(): {
  take: (instead?: () => HTMLElement | null | undefined) => void;
  giveBack: () => Promise<void>;
} {
  let held: HTMLElement | null = null;
  let insteadOfHeld: (() => HTMLElement | null | undefined) | undefined;

  const focused = () => {
    const now = document.activeElement;
    return now instanceof HTMLElement && now !== document.body && !now.matches(':disabled') ? now : null;
  };

  return {
    take(instead) {
      const now = focused();
      if (!now) return;
      held = now;
      insteadOfHeld = instead;
    },
    async giveBack() {
      await tick();
      if (!held?.isConnected || focused()) {
        held = null;
        return;
      }
      (held.matches(':disabled') ? insteadOfHeld?.() : held)?.focus({ preventScroll: true });
      if (focused()) held = null;
    },
  };
}

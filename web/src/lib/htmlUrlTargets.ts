import { tick } from 'svelte';

// What the pages do with the addresses the API hands out as `html_url`
// (card_dca6f5ecbc87). The server holds each template to the page it names —
// `every_html_url_names_a_page_the_web_app_serves` in `rg-http` — so a page
// that stops honouring its fragment or query parameter fails that test.

/**
 * The id a `?pipeline=<id>` / `?release=<id>` parameter names: a positive
 * integer, or `null` for anything else.
 */
export function linkedId(raw: string | null): number | null {
  if (raw === null || !/^[1-9][0-9]*$/.test(raw)) return null;
  const id = Number(raw);
  return Number.isSafeInteger(id) ? id : null;
}

/** The id a fragment such as `#comment-41` names, if it names one. */
export function fragmentId(hash: string): string | null {
  try {
    return decodeURIComponent(hash.slice(1)) || null;
  } catch {
    return null;
  }
}

/**
 * Bring `element` into view and the keyboard with it: the next Tab goes on from
 * there, and a screen reader says what it is.
 */
export function reveal(element: Element, options: ScrollIntoViewOptions = { block: 'start' }): void {
  element.scrollIntoView?.(options);
  if (!(element instanceof HTMLElement)) return;
  element.focus({ preventScroll: true });
  if (document.activeElement === element) return;
  // Not asked of `tabIndex`: an `<a>` that leads nowhere says 0 and takes no focus.
  element.tabIndex = -1;
  element.focus({ preventScroll: true });
}

/**
 * Whether somebody is at work where the focus is: typing, or in a dialog, which
 * hears no Escape and holds no Tab once the focus has left it.
 */
function isFocusTaken(): boolean {
  return Boolean(
    document.querySelector('[role="dialog"]')
      ?? document.activeElement?.closest(
        'input, textarea, select, [contenteditable]:not([contenteditable="false"])',
      ),
  );
}

/**
 * [`reveal`] the element the URL fragment names, once the page has rendered it.
 *
 * A comment's `html_url` is `…/issues/3#comment-41`, and a browser only scrolls
 * to a fragment that exists when the document loads — a comment fetched
 * afterwards is never reached. A page calls this after its data has arrived,
 * with a `find` of its own when only a part of it is meant. Nobody has asked for
 * it at that moment, so whoever [`isFocusTaken`] tells of is left alone.
 */
export async function revealHash(
  find: (id: string) => Element | null = (id) => document.getElementById(id),
): Promise<void> {
  if (typeof window === 'undefined') return;
  const id = fragmentId(window.location.hash);
  if (!id) return;
  await tick();
  const element = find(id);
  if (element && !isFocusTaken()) reveal(element);
}

import { reveal, revealHash } from '#lib/htmlUrlTargets';
import { findPlace, type TextPlaces } from '#lib/utils/markdown';

/**
 * Follows the links to the places of a text that a page shows, the one in its
 * address among them. A link finds nothing outside the text, whose words are
 * somebody else's.
 *
 * To be made while the component is: `address` says which text the page is
 * about, `places` what `renderDocument` found in it, and `content` is bound to
 * the element that shows it.
 */
export function headingLinks(address: () => unknown, places: () => TextPlaces) {
  let content = $state<HTMLElement>();
  // The address names a place and the text was not there to look in.
  let isDue = false;

  function follow() {
    isDue = !content;
    void revealHash((name) => findPlace(content, places(), name));
  }

  $effect(() => {
    address();
    isDue = true;
  });
  // Not each time the text appears: whoever looks at something else on the page
  // and comes back is where they were.
  $effect(() => {
    if (content && isDue) follow();
  });
  $effect(() => {
    window.addEventListener('hashchange', follow);
    return () => window.removeEventListener('hashchange', follow);
  });

  return {
    get content() {
      return content;
    },
    set content(element: HTMLElement | undefined) {
      content = element;
    },
    /** Go to a heading chosen from a list of them. */
    show(id: string) {
      const heading = findPlace(content, places(), id);
      if (heading) reveal(heading, { behavior: 'smooth' });
    },
  };
}

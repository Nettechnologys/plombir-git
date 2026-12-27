import { marked } from 'marked';
import { fragmentId } from '#lib/htmlUrlTargets';
import { resolveRepositoryLinks, type RepositoryLinkTargets } from '#lib/repoReadme';
import { escapeHtml } from '#lib/utils/search';
import { elementsBelow, htmlTagName, parseBody, unwrapElement } from '#lib/utils/untrustedDom';

const ALLOWED_TAGS = new Set([
  'a',
  'blockquote',
  'br',
  'code',
  'del',
  'em',
  'h1',
  'h2',
  'h3',
  'h4',
  'h5',
  'h6',
  'hr',
  'img',
  'input',
  'li',
  'ol',
  'p',
  'pre',
  'strong',
  'table',
  'tbody',
  'td',
  'th',
  'thead',
  'tr',
  'ul',
]);

const GLOBAL_ATTRIBUTES = new Set(['title']);
const ATTRIBUTES_BY_TAG: Record<string, Set<string>> = {
  a: new Set(['href', 'title']),
  code: new Set(['class']),
  img: new Set(['alt', 'src', 'title']),
  td: new Set(['align']),
  th: new Set(['align']),
};

function isSafeClassName(value: string): boolean {
  return /^[a-z0-9_:\-\s]+$/i.test(value);
}

function isSafeUrl(value: string, schemes: string[]): boolean {
  const trimmed = value.trim();
  if (!trimmed) return false;
  if (trimmed.startsWith('#') || trimmed.startsWith('/') || trimmed.startsWith('./') || trimmed.startsWith('../')) {
    return true;
  }

  try {
    const url = new URL(trimmed, 'https://plombir-git.local');
    return schemes.includes(url.protocol);
  } catch {
    return false;
  }
}

function isAllowedAttribute(tagName: string, attrName: string, value: string): boolean {
  if (attrName.startsWith('on')) return false;
  if (GLOBAL_ATTRIBUTES.has(attrName)) return true;
  if (!ATTRIBUTES_BY_TAG[tagName]?.has(attrName)) return false;
  if (attrName === 'href' && !isSafeUrl(value, ['http:', 'https:', 'mailto:'])) return false;
  if (attrName === 'src' && !isSafeUrl(value, ['http:', 'https:'])) return false;
  if (attrName === 'class' && !isSafeClassName(value)) return false;
  if (attrName === 'align' && !['left', 'center', 'right'].includes(value.toLowerCase())) return false;
  return true;
}

/**
 * `- [x]` becomes a checkbox, the one control a text may put in a page. It says
 * whether an item is done and does nothing: whatever else it brought goes, and
 * it is disabled whether the text said so or not.
 */
function sanitizeInput(element: Element) {
  if (element.getAttribute('type')?.toLowerCase() !== 'checkbox') {
    unwrapElement(element);
    return;
  }
  const checked = element.hasAttribute('checked');
  for (const attr of Array.from(element.attributes)) element.removeAttributeNode(attr);
  element.setAttribute('type', 'checkbox');
  element.setAttribute('disabled', '');
  if (checked) element.setAttribute('checked', '');
}

/**
 * A screen reader comes upon the box apart from the words beside it, so it gets
 * them for a name: up to the next box, or the list of the item's parts.
 */
function nameCheckbox(box: Element) {
  let name = '';
  for (let node = box.nextSibling; node; node = node.nextSibling) {
    if (node instanceof Element) {
      if (node.matches('input, ul, ol') || node.querySelector('input, ul, ol')) break;
      if (node.matches('br')) name += ' ';
    }
    name += node.textContent;
  }
  name = name.replace(/\s+/g, ' ').trim();
  if (name) box.setAttribute('aria-label', name);
}

function sanitizeElement(element: Element) {
  const tagName = htmlTagName(element);
  if (tagName === null || !ALLOWED_TAGS.has(tagName)) {
    unwrapElement(element);
    return;
  }
  // From here on it is none of the elements that answer with others.
  if (tagName === 'input') {
    sanitizeInput(element);
    return;
  }

  for (const attr of Array.from(element.attributes)) {
    const attrName = attr.name.toLowerCase();
    if (!isAllowedAttribute(tagName, attrName, attr.value)) {
      element.removeAttributeNode(attr);
    }
  }

  if (tagName === 'a') {
    element.setAttribute('rel', 'nofollow noopener noreferrer');
  }
}

function sanitizePass(html: string): string {
  const body = parseBody(html);
  for (const element of elementsBelow(body)) sanitizeElement(element);
  for (const box of Array.from(body.querySelectorAll('input'))) nameCheckbox(box);
  return body.innerHTML;
}

// One pass is parse -> sanitize -> serialize, and the caller hands the result to
// `{@html}`, which parses it a second time. Payloads that survive a sanitizer
// exploit exactly that gap: markup which means one thing to the first parse and
// another to the second (mXSS — typically via `<svg>`/`<math>` foreign content
// being unwrapped into HTML context). Re-running the sanitizer over its own
// output until it stops changing closes the gap by construction: what we return
// is a fixpoint, so the browser's final parse sees markup that has already been
// sanitized in exactly that form.
const MAX_SANITIZE_PASSES = 4;

export function sanitizeHtml(html: string): string {
  if (typeof DOMParser === 'undefined') {
    // Deliberately no regex fallback. There used to be one, and it was the only
    // branch the CI gate ever exercised (the app is browser-only: `ssr = false`
    // and `prerender = false` in src/routes/+layout.ts) — it shipped a
    // `javascript&#58;` bypass, because it validated attribute values before
    // HTML entities were decoded. Two implementations of one security
    // boundary means the weaker one is the one that eventually runs. If server
    // rendering is ever turned on, give this code a real DOM; do not reintroduce
    // a second sanitizer.
    throw new Error(
      'sanitizeHtml requires a DOM (DOMParser); see src/lib/utils/markdown.ts'
    );
  }

  let current = sanitizePass(html);
  for (let pass = 1; pass < MAX_SANITIZE_PASSES; pass += 1) {
    const next = sanitizePass(current);
    if (next === current) return current;
    current = next;
  }

  // Markup that still re-interprets itself after four passes is not content we
  // can render safely. Fail closed rather than hand the browser something whose
  // meaning we could not pin down.
  return '';
}

/**
 * Markdown to sanitized HTML. A file of a repository passes `links`, and its
 * relative links and images are pointed into the repository before the
 * sanitizer runs — so the addresses it writes are checked like any other.
 *
 * A text that cannot be rendered is shown as it was typed: one of them must not
 * take the page and everything else on it along.
 */
export function renderMarkdown(content: string, links?: RepositoryLinkTargets): string {
  try {
    const html = marked.parse(content || '', { async: false }) as string;
    return sanitizeHtml(links ? resolveRepositoryLinks(html, links) : html);
  } catch (error) {
    console.error('a Markdown text could not be rendered', error);
    return `<p>${escapeHtml(content || '').replace(/\r?\n/g, '<br>')}</p>`;
  }
}

/**
 * What the id of a heading begins with, as on GitHub. The page looks for things
 * of its own by an id, and the words of a heading are somebody else's.
 */
const HEADING_ID_PREFIX = 'user-content-';

export interface TextHeading {
  /** What a link to the heading names. */
  id: string;
  /** What a link names that was made while ids left out most letters. */
  formerId: string;
  text: string;
  level: number;
}

/** The words of `text`, with the marks of their letters: an accent, a vowel sign. */
function headingSlug(text: string): string {
  const plain = text.normalize('NFC').toLowerCase().replace(/[\ufe0e\ufe0f]/g, '');
  return plain.match(/(?:\p{L}\p{M}*|[\p{N}_])+/gu)?.join('-') ?? 'section';
}

/** Never to change: the links that are out there are made of it. */
function formerSlug(text: string): string {
  const slug = (others: RegExp) => text.toLowerCase().replace(others, '-').replace(/^-|-$/g, '');
  return slug(/[^\w\u4e00-\u9fff]+/g) || slug(/[^\p{L}\p{N}_]+/gu) || 'section';
}

/** `slugs`, each different from the others and from all of `used`. */
function numbered(slugs: string[], used: Iterable<string> = []): string[] {
  const others = new Set(used);
  const taken = new Set([...others, ...slugs]);
  const lastNumber = new Map<string, number>();
  return slugs.map((slug) => {
    let number = lastNumber.get(slug) ?? 0;
    do number += 1;
    while (number > 1 ? taken.has(`${slug}-${number}`) : others.has(slug));
    lastNumber.set(slug, number);
    return number > 1 ? `${slug}-${number}` : slug;
  });
}

/** The heading that `name` names. No id is what another heading was called. */
function headingNamed(headings: TextHeading[], name: string): TextHeading | undefined {
  const composed = name.normalize('NFC');
  return headings.find(({ id, formerId }) => id === composed || formerId === name);
}

/**
 * Rendered Markdown whose headings can be linked to, and what they are. Of
 * headings that read the same, the second is `-2`. The links of the text to its
 * own headings lead there; every other link has to look with `findHeading`.
 */
export function withHeadingIds(html: string): { html: string; headings: TextHeading[] } {
  try {
    const body = parseBody(html);
    const elements = elementsBelow(body);
    const found = elements.flatMap((element) => {
      const level = /^h([1-6])$/.exec(htmlTagName(element) ?? '')?.[1];
      const text = element.textContent?.trim();
      return level && text ? [{ element, text, level: Number(level) }] : [];
    });

    const formerIds = numbered(found.map(({ text }) => formerSlug(text)));
    // A heading that lost no letters keeps its id, whatever the others get.
    const renamed = found.filter(({ text }) => headingSlug(text) !== formerSlug(text));
    const newIds = numbered(renamed.map(({ text }) => headingSlug(text)), formerIds);
    const idOf = new Map(renamed.map(({ element }, index) => [element, newIds[index]]));
    const byName = new Map<string, string>();
    const headings = found.map(({ element, text, level }, index) => {
      const formerId = formerIds[index];
      const id = idOf.get(element) ?? formerId;
      element.setAttribute('id', HEADING_ID_PREFIX + id);
      byName.set(id, id).set(formerId, id);
      return { id, formerId, text, level };
    });

    for (const element of elements) {
      const href = htmlTagName(element) === 'a' ? element.getAttribute('href') : null;
      const name = (href?.startsWith('#') ? fragmentId(href) : null) ?? '';
      const id = byName.get(name) ?? byName.get(name.normalize('NFC'));
      // One whose new address is what another heading is called finds it as it is.
      if (id && !byName.has(HEADING_ID_PREFIX + id)) element.setAttribute('href', `#${encodeURIComponent(HEADING_ID_PREFIX + id)}`);
    }
    return { html: body.innerHTML, headings };
  } catch (error) {
    console.error('the headings of a text could not be read', error);
    return { html, headings: [] };
  }
}

/**
 * The one of `headings` that `name` names, in the `content` that shows them: with
 * the prefix or, as in older links, without.
 */
export function findHeading(
  content: Element | undefined,
  headings: TextHeading[],
  name: string,
): Element | null {
  const heading = headingNamed(headings, name)
    ?? (name.startsWith(HEADING_ID_PREFIX)
      ? headingNamed(headings, name.slice(HEADING_ID_PREFIX.length))
      : undefined);
  if (!heading) return null;
  const shown = Array.from(content?.querySelectorAll('h1, h2, h3, h4, h5, h6') ?? []);
  return shown.find((element) => element.getAttribute('id') === HEADING_ID_PREFIX + heading.id) ?? null;
}

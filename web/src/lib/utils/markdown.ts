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
  text: string;
  level: number;
}

function headingSlug(text: string): string {
  const slug = (others: RegExp) => text.toLowerCase().replace(others, '-').replace(/^-|-$/g, '');
  // The first is how the links that are out there were made. It has nothing left
  // of a heading in, say, Russian.
  return slug(/[^\w\u4e00-\u9fff]+/g) || slug(/[^\p{L}\p{N}_]+/gu) || 'section';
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
      return level && text ? [{ element, text, level: Number(level), slug: headingSlug(text) }] : [];
    });

    const taken = new Set(found.map(({ slug }) => slug));
    const lastNumber = new Map<string, number>();
    const headings = found.map(({ element, text, level, slug }) => {
      let number = lastNumber.get(slug) ?? 0;
      do number += 1;
      while (number > 1 && taken.has(`${slug}-${number}`));
      lastNumber.set(slug, number);
      const id = number > 1 ? `${slug}-${number}` : slug;
      element.setAttribute('id', HEADING_ID_PREFIX + id);
      return { id, text, level };
    });

    const ids = new Set(headings.map(({ id }) => id));
    for (const element of elements) {
      const href = htmlTagName(element) === 'a' ? element.getAttribute('href') : null;
      const id = href?.startsWith('#') ? fragmentId(href) : null;
      if (id && ids.has(id)) element.setAttribute('href', `#${encodeURIComponent(HEADING_ID_PREFIX + id)}`);
    }
    return { html: body.innerHTML, headings };
  } catch (error) {
    console.error('the headings of a text could not be read', error);
    return { html, headings: [] };
  }
}

/** The heading in `content` that `id` names, with the prefix or, as in older links, without. */
export function findHeading(content: Element | undefined, id: string): Element | null {
  const headings = Array.from(content?.querySelectorAll('h1, h2, h3, h4, h5, h6') ?? []);
  const named = (name: string) => headings.find((heading) => heading.getAttribute('id') === name);
  return named(HEADING_ID_PREFIX + id) ?? (id.startsWith(HEADING_ID_PREFIX) ? named(id) : null) ?? null;
}

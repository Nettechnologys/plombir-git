/**
 * Reading a tree that was parsed from somebody else's HTML.
 *
 * A form answers with its fields, and a document with its pictures and forms,
 * before it answers with a property of its own: whoever writes the HTML chooses
 * what `form.parentNode` is. The prototypes cannot be renamed from there, so
 * they are asked instead, by everything that goes through such a tree.
 */

function read(prototype: object, name: string, of: object): unknown {
  return Reflect.get(prototype, name, of);
}

/** The body of `html` as a document of its own, in which nothing runs or loads. */
export function parseBody(html: string): HTMLElement {
  const parsed = new DOMParser().parseFromString(html, 'text/html');
  return read(Document.prototype, 'body', parsed) as HTMLElement;
}

/** Every element below `root`, as they stand now, in the order of the text. */
export function elementsBelow(root: Element): Element[] {
  const walker = Document.prototype.createTreeWalker.call(document, root, NodeFilter.SHOW_ELEMENT);
  const elements: Element[] = [];
  while (walker.nextNode()) elements.push(walker.currentNode as Element);
  return elements;
}

/** The name of an HTML element; `null` for one of SVG or MathML. */
export function htmlTagName(element: Element): string | null {
  if (read(Element.prototype, 'namespaceURI', element) !== 'http://www.w3.org/1999/xhtml') return null;
  return read(Element.prototype, 'localName', element) as string;
}

export function attributeOf(element: Element, name: string): string | null {
  return Element.prototype.getAttribute.call(element, name);
}

/** Marks the place where an element is: an empty one with `id` goes before it. */
export function markBefore(element: Element, id: string) {
  const mark = Document.prototype.createElement.call(document, 'span');
  mark.id = id;
  Element.prototype.before.call(element, mark);
}

/** Puts what is in an element in its place. */
export function unwrapElement(element: Element) {
  const parent = read(Node.prototype, 'parentNode', element) as ParentNode | null;
  if (!parent) return;
  const next = () => read(Node.prototype, 'firstChild', element) as ChildNode | null;
  for (let child = next(); child; child = next()) {
    Node.prototype.insertBefore.call(parent, child, element);
  }
  Node.prototype.removeChild.call(parent, element);
}

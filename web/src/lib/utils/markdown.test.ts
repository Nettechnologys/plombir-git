import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { renderDocument, renderMarkdown, sanitizeHtml, withHeadingIds } from './markdown';

// The tags `sanitizeHtml` is allowed to emit, restated here on purpose. If the
// test imported the allowlist from the module it would assert "the sanitizer
// agrees with itself"; written out, it asserts what the DOM is allowed to
// receive, and widening the allowlist has to be a deliberate edit in two places.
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
	'ul'
]);

const SAFE_SCHEMES = new Set(['http:', 'https:', 'mailto:']);

/**
 * The invariant, asserted over a parsed tree rather than over the output string.
 * String matching only proves that the payloads we happened to think of are
 * absent — and it produces false alarms, because `onerror=` sitting inside a
 * text node or an attribute *value* is inert. What matters is what the parser
 * builds: no tag outside the allowlist, no event handler, no `style`, no URL
 * outside http/https/mailto.
 */
function expectInertTree(root: Element, label: string) {
	const walker = root.ownerDocument.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);

	while (walker.nextNode()) {
		const element = walker.currentNode as Element;
		const tagName = element.tagName.toLowerCase();
		expect(ALLOWED_TAGS, `tag <${tagName}> survived in ${label}`).toContain(tagName);

		for (const attr of Array.from(element.attributes)) {
			const name = attr.name.toLowerCase();
			expect(name.startsWith('on'), `attribute ${name} survived in ${label}`).toBe(false);
			expect(name, `attribute ${name} survived in ${label}`).not.toBe('style');

			if (tagName === 'input') {
				expect(['type', 'disabled', 'checked', 'aria-label'], `input ${name} survived in ${label}`).toContain(name);
			}

			if (name === 'href' || name === 'src') {
				const resolved = new URL(attr.value, 'https://plombir-git.local');
				expect(SAFE_SCHEMES, `${name}="${attr.value}" survived in ${label}`).toContain(
					resolved.protocol
				);
			}
		}

		// The one form control there is shows a state and takes no input.
		if (tagName === 'input') {
			expect(element.getAttribute('type'), `an input survived in ${label}`).toBe('checkbox');
			expect(element.hasAttribute('disabled'), `a live checkbox survived in ${label}`).toBe(true);
		}
	}
}

function expectInertMarkup(html: string) {
	// Parse #1: how the sanitizer itself sees the markup.
	const doc = new DOMParser().parseFromString(html, 'text/html');
	expectInertTree(doc.body, `parsed output of: ${html}`);

	// Parse #2: how the app actually consumes it. `{@html}` assigns to innerHTML
	// on a live document, which is a different insertion mode than DOMParser —
	// and that gap is exactly what mXSS payloads are built to exploit.
	//
	// Known limit, stated rather than papered over: jsdom parses with scripting
	// disabled, so `<noscript>` content becomes markup here where a real browser
	// (scripting enabled) would treat it as raw text. It cannot produce a false
	// green for us — `noscript` is not in the allowlist, so it never survives
	// into the output — but a payload class that needs scripting-enabled parsing
	// to trigger would need a real browser to reproduce.
	const host = document.createElement('div');
	host.innerHTML = html;
	expectInertTree(host, `live insertion of: ${html}`);
}

/**
 * Every result must be a fixpoint. The browser parses our output a second time;
 * if a second sanitize pass changes it, the two parses disagreed and the markup
 * we shipped is not the markup we vetted.
 */
function expectStable(html: string) {
	expect(sanitizeHtml(html), `not a fixpoint: ${html}`).toBe(html);
}

function sanitized(payload: string): string {
	const out = sanitizeHtml(payload);
	expectInertMarkup(out);
	expectStable(out);
	return out;
}

describe('sanitizeHtml runs the implementation the browser runs', () => {
	// The regression this whole suite exists for: the previous gate loaded the
	// module in bare Node, where `DOMParser` is absent, so it asserted a regex
	// fallback that no browser ever executed while the real path went untested.
	it('exercises the DOMParser path, not a substitute', () => {
		expect(typeof DOMParser).not.toBe('undefined');
		expect(typeof NodeFilter).not.toBe('undefined');
	});

	it('refuses to sanitize without a DOM instead of degrading to a weaker branch', () => {
		const saved = Reflect.get(globalThis, 'DOMParser');
		Reflect.deleteProperty(globalThis, 'DOMParser');
		try {
			expect(() => sanitizeHtml('<p>x</p>')).toThrow(/requires a DOM/);
		} finally {
			Reflect.set(globalThis, 'DOMParser', saved);
		}
		// Guard against the restore silently failing and poisoning later tests.
		expect(sanitizeHtml('<p>x</p>')).toBe('<p>x</p>');
	});
});

describe('sanitizeHtml rejects script-bearing URLs', () => {
	const payloads: Record<string, string> = {
		plain: '<a href="javascript:alert(1)">x</a>',
		'mixed case': '<a href="JaVaScRiPt:alert(1)">x</a>',
		'leading whitespace': '<a href="   javascript:alert(1)">x</a>',
		// The bypass found in the deleted regex branch: it validated the raw
		// attribute text, so the colon hidden in an entity read as a relative path.
		'entity colon, decimal': '<a href="javascript&#58;alert(1)">x</a>',
		'entity colon, hex': '<a href="javascript&#x3a;alert(1)">x</a>',
		'entity first letter': '<a href="&#106;avascript:alert(1)">x</a>',
		'embedded tab': '<a href="java&#09;script:alert(1)">x</a>',
		'embedded newline': '<a href="java&#10;script:alert(1)">x</a>',
		'embedded carriage return': '<a href="java&#13;script:alert(1)">x</a>',
		'leading control character': '<a href="&#01;javascript:alert(1)">x</a>',
		'on img src': '<img src="javascript:alert(1)">',
		'data url': '<a href="data:text/html,<script>alert(1)</script>">x</a>',
		'vbscript url': '<a href="vbscript:msgbox(1)">x</a>'
	};

	for (const [name, payload] of Object.entries(payloads)) {
		it(`strips the URL attribute: ${name}`, () => {
			const out = sanitized(payload);
			expect(out).not.toMatch(/href=/i);
			expect(out).not.toMatch(/src=/i);
			expect(out.toLowerCase()).not.toContain('javascript');
		});
	}

	it('strips it through the markdown pipeline too', () => {
		const out = renderMarkdown('[x](javascript:alert\\(1\\))');
		expectInertMarkup(out);
		expect(out).not.toMatch(/href=/i);
		expect(out.toLowerCase()).not.toContain('javascript');
	});
});

describe('sanitizeHtml removes event handlers', () => {
	const payloads: Record<string, string> = {
		onerror: '<p><img src="/logo.png" onerror="alert(1)"></p>',
		onclick: '<a href="https://example.com" onclick="alert(1)">safe</a>',
		'uppercase ONERROR': '<img src="/logo.png" ONERROR="alert(1)">',
		unquoted: '<img src=/logo.png onerror=alert(1)>',
		'on an unwrapped tag': '<div onmouseover="alert(1)"><strong>ok</strong></div>',
		onfocus: '<a href="#x" onfocus="alert(1)" autofocus>x</a>'
	};

	for (const [name, payload] of Object.entries(payloads)) {
		it(`drops the handler: ${name}`, () => {
			const out = sanitized(payload);
			expect(out.toLowerCase()).not.toContain('alert(1)');
		});
	}
});

describe('sanitizeHtml drops tags outside the allowlist', () => {
	const payloads: Record<string, string> = {
		script: '<script>alert(1)</script><strong>ok</strong>',
		'svg with script': '<svg><script>alert(1)</script></svg><strong>ok</strong>',
		math: '<math><mtext>x</mtext></math><strong>ok</strong>',
		iframe: '<iframe src="https://evil.example"></iframe><strong>ok</strong>',
		object: '<object data="https://evil.example"></object><strong>ok</strong>',
		embed: '<embed src="https://evil.example"><strong>ok</strong>',
		base: '<base href="https://evil.example"><strong>ok</strong>',
		form: '<form action="https://evil.example"><strong>ok</strong></form>',
		style: '<style>body{background:url(javascript:alert(1))}</style><strong>ok</strong>',
		'style attribute': '<p style="background:url(javascript:alert(1))"><strong>ok</strong></p>'
	};

	for (const [name, payload] of Object.entries(payloads)) {
		it(`neutralizes: ${name}`, () => {
			const out = sanitized(payload);
			expect(out).toContain('<strong>ok</strong>');
			expect(out.toLowerCase()).not.toContain('<script');
			expect(out.toLowerCase()).not.toContain('<svg');
			expect(out.toLowerCase()).not.toContain('<iframe');
		});
	}
});

describe('sanitizeHtml survives markup that reinterprets itself (mXSS)', () => {
	// Unwrapping `<svg>`/`<math>` moves their children from foreign content into
	// HTML context, where the same bytes can parse differently. These are the
	// published shapes of that attack against unwrap-based sanitizers.
	const payloads: Record<string, string> = {
		'svg style breakout':
			'<svg></p><style><a id="</style><img src=1 onerror=alert(1)>"></style></p></svg>',
		'math mglyph style':
			'<math><mtext><table><mglyph><style><!--</style><img title="--><img src=x onerror=alert(1)>">',
		'svg raw text': '<svg><style><img src=x onerror=alert(1)></style></svg>',
		'noscript breakout': '<noscript><p title="</noscript><img src=x onerror=alert(1)>"></noscript>',
		'form mglyph': '<form><math><mtext></form><form><mglyph><style></math><img src onerror=alert(1)>',
		'nested comment': '<svg><!--</svg><img src=x onerror=alert(1)>-->',
		'textarea breakout': '<textarea><p title="</textarea><img src=x onerror=alert(1)>">'
	};

	for (const [name, payload] of Object.entries(payloads)) {
		it(`stays inert after a second parse: ${name}`, () => {
			// `sanitized()` is the whole assertion here, and it is a strong one:
			// the output is re-parsed twice (DOMParser and live `innerHTML`,
			// the two insertion modes that disagree in an mXSS) and required to
			// be a sanitizer fixpoint. A payload that reinterprets itself fails
			// at least one of the three.
			//
			// Not asserted on the string: several of these leave `onerror=` text
			// behind inside an attribute *value* (`<p title="...onerror=...">`)
			// or a text node, where it is inert. Grepping the output would flag
			// those and miss a handler smuggled in through an unusual tag name —
			// which is why the check reads the tree the parser built instead.
			sanitized(payload);
		});
	}
});

describe('sanitizeHtml keeps the checkboxes of a task list, and no other input', () => {
	const DONE = '<input type="checkbox" disabled="" checked="">';
	const OPEN = '<input type="checkbox" disabled="">';

	it('shows what is done and what is not (card_01d6c94e1543)', () => {
		const out = renderMarkdown('- [x] price\n- [ ] stock');
		expectInertMarkup(out);
		expectStable(out);
		const host = document.createElement('div');
		host.innerHTML = out;
		const items = Array.from(host.querySelectorAll('li'));
		expect(items.map((item) => item.textContent?.trim())).toEqual(['price', 'stock']);
		expect(items.map((item) => item.querySelector('input')?.checked)).toEqual([true, false]);
	});

	it('names a box after what stands beside it', () => {
		const named: Record<string, (string | null)[]> = {
			'- [x] the **new** `price`\n- [ ] a [link](/x)': ['the new price', 'a link'],
			'- [ ] with its parts\n  - [x] one\n  - [ ] two': ['with its parts', 'one', 'two'],
			'- [ ] in a paragraph\n\n  and another\n\n- [x] done': ['in a paragraph', 'done'],
			'- [ ] over<br>two  lines': ['over two lines'],
			'<p><input type="checkbox"> a <input type="checkbox"> b</p>': ['a', 'b'],
			'- [ ] "x" &lt;b onclick="alert(1)"&gt;': ['"x" <b onclick="alert(1)">'],
			'<p>a <input type="checkbox" aria-label="b" aria-hidden="true"></p>': [null],
		};
		for (const [text, names] of Object.entries(named)) {
			const out = renderMarkdown(text);
			expectInertMarkup(out);
			expectStable(out);
			const host = document.createElement('div');
			host.innerHTML = out;
			const boxes = Array.from(host.querySelectorAll('input'));
			expect(boxes.map((box) => box.getAttribute('aria-label')), text).toEqual(names);
		}
	});

	it('does so in a file of a repository too, whose links are resolved first', () => {
		const out = renderMarkdown('- [x] [guide](guide.md)\n\n- [ ] later', {
			directory: 'docs',
			page: (path) => `/alice/demo/blob/main/${path}`,
			image: (path) => `/raw/${path}`,
		});
		expectInertMarkup(out);
		expect(out).toContain('<input type="checkbox" disabled="" checked="" aria-label="guide">');
		expect(out).toContain('<input type="checkbox" disabled="" aria-label="later">');
		expect(out).toContain('href="/alice/demo/blob/main/docs/guide.md"');
	});

	// Whatever a checkbox brings along is taken off it.
	const boxes: Record<string, [string, string]> = {
		live: ['<input type="checkbox">', OPEN],
		'mixed case': ['<INPUT TYPE="CheckBox" CHECKED>', DONE],
		handlers: ['<input type="checkbox" checked onclick="alert(1)" onfocus="alert(1)" autofocus>', DONE],
		'a field of a form': [
			'<input type="checkbox" name="a" value="b" form="f" formaction="javascript:alert(1)" required>',
			OPEN,
		],
		looks: ['<input type="checkbox" style="position:fixed;inset:0" class="x" id="y" title="z">', OPEN],
		'a value where none belongs': ['<input type="checkbox" checked="javascript:alert(1)">', DONE],
		'two types, of which the first counts': ['<input type="checkbox" type="image" src="/x">', OPEN],
	};

	for (const [name, [payload, box]] of Object.entries(boxes)) {
		it(`leaves a checkbox its state alone: ${name}`, () => {
			expect(sanitized(`<p>${payload}</p>`)).toBe(`<p>${box}</p>`);
		});
	}

	const others: Record<string, string> = {
		'no type': '<input>',
		'an empty type': '<input type="">',
		'an unknown type, which is a text field': '<input type="checkbox2">',
		'a type with a space, which is a text field': '<input type=" checkbox">',
		text: '<input type="text" onfocus="alert(1)" autofocus>',
		password: '<input type="password" name="password">',
		image: '<input type="image" src="x" onerror="alert(1)">',
		'image with a script': '<input type="image" src="javascript:alert(1)">',
		submit: '<input type="submit" formaction="javascript:alert(1)">',
		button: '<input type="button" onclick="alert(1)" value="x">',
		radio: '<input type="radio" checked disabled>',
		hidden: '<input type="hidden" name="x" value="y">',
		file: '<input type="file">',
		'two types, of which the first counts': '<input type="image" type="checkbox" src="x">',
	};

	for (const [name, payload] of Object.entries(others)) {
		it(`drops the input: ${name}`, () => {
			expect(sanitized(`<p>a${payload}b</p>`)).toBe('<p>ab</p>');
		});
	}

	const nested: Record<string, string> = {
		svg: '<svg><input type="checkbox"><img src=x onerror=alert(1)></svg>',
		'svg style': '<svg><style><input type="checkbox" title="</style><img src=x onerror=alert(1)>"></svg>',
		math: '<math><mtext><input type="checkbox" onclick="alert(1)"><input type="text"></math>',
		select: '<select><input type="checkbox" onclick="alert(1)"></select>',
		table: '<table><input type="checkbox" onclick="alert(1)"><tr><td>x</td></tr></table>',
		form: '<form action="javascript:alert(1)"><input type="checkbox"><button>go</button></form>',
	};

	for (const [name, payload] of Object.entries(nested)) {
		it(`stays inert inside ${name}`, () => {
			sanitized(payload);
		});
	}
});

/**
 * A form answers with its fields, and a document with its pictures and forms,
 * before either answers with its own properties. jsdom does not do that, so this
 * parser puts the names where a browser would find them.
 */
class NamingParser extends DOMParser {
	parseFromString(html: string, type: DOMParserSupportedType): Document {
		const doc = super.parseFromString(html, type);
		const body = doc.body;
		const answerWith = (owner: object, called: (name: string) => Element[], names: Iterable<string>) => {
			for (const name of names) {
				const own = Object.getOwnPropertyDescriptor(owner, name);
				if (!name || (own && !own.configurable)) continue;
				Object.defineProperty(owner, name, {
					configurable: true,
					get() {
						const found = called(name);
						if (found.length === 0) return Reflect.get(Object.getPrototypeOf(owner), name, owner);
						return found.length === 1 ? found[0] : found;
					},
				});
			}
		};
		const read = (node: Element, attribute: string): string =>
			Element.prototype.getAttribute.call(node, attribute) ?? '';
		const labels = (nodes: Element[]) =>
			new Set(nodes.flatMap((node) => [read(node, 'name'), read(node, 'id')]));
		const is = (name: string) => (node: Element) => read(node, 'name') === name || read(node, 'id') === name;
		const all = (selector: string) => Array.from(body.querySelectorAll(selector));
		for (const form of all('form')) {
			const id = read(form, 'id');
			const mine = () => [
				...Array.from(Element.prototype.querySelectorAll.call(form, 'input, button, img')),
				...(id ? all('input, button').filter((field) => read(field, 'form') === id) : []),
			];
			answerWith(form, (name) => mine().filter(is(name)), labels(mine()));
		}
		const known = () => all('img, form, embed, iframe, object');
		answerWith(doc, (name) => known().filter(is(name)), labels(known()));
		return doc;
	}
}

describe('sanitizeHtml reads a tree whose elements are named like its properties', () => {
	const OK = '<strong>ok</strong>';

	beforeEach(() => vi.stubGlobal('DOMParser', NamingParser));
	afterEach(() => vi.unstubAllGlobals());

	it('is asked by a parser that names like a browser', () => {
		const doc = new DOMParser().parseFromString(
			'<form id="f"><input name="parentNode"></form><input name="firstChild" form="f"><img name="body">',
			'text/html',
		);
		const form = doc.querySelector('form')!;
		expect((form.parentNode as Element).localName).toBe('input');
		expect((form.firstChild as Element).getAttribute('name')).toBe('firstChild');
		expect(doc.body.localName).toBe('img');
	});

	function propertiesOf(...prototypes: object[]): string[] {
		const names = new Set<string>();
		for (let prototype of prototypes) {
			for (; prototype && prototype !== Object.prototype; prototype = Object.getPrototypeOf(prototype)) {
				for (const name of Object.getOwnPropertyNames(prototype)) {
					if (!/^on|constructor/.test(name)) names.add(name);
				}
			}
		}
		return [...names];
	}

	it('knows the properties a browser has', () => {
		expect(propertiesOf(Element.prototype)).toEqual(
			expect.arrayContaining(['firstChild', 'parentNode', 'attributes', 'tagName', 'insertBefore']),
		);
		expect(propertiesOf(Document.prototype)).toEqual(
			expect.arrayContaining(['body', 'createTreeWalker', 'querySelectorAll']),
		);
	});

	/** `names` by the handful, each of them once and then twice: of two elements
	 *  with one name the answer is a list. */
	function handfuls(names: string[]): string[][] {
		const all: string[][] = [];
		for (let at = 0; at < names.length; at += 8) {
			const some = names.slice(at, at + 8);
			all.push(some, [...some, ...some]);
		}
		return all;
	}

	it('takes a form apart whatever its fields are called', () => {
		for (const names of handfuls(propertiesOf(Element.prototype))) {
			const fields = names.map((name) => `<input name="${name}">`).join('');
			expect(sanitizeHtml(`<form>${fields}${OK}</form>`), names.join()).toBe(OK);
		}
	});

	it('takes a document whatever its pictures and forms are called', () => {
		const links = {
			directory: '',
			page: (path: string) => `/blob/${path}`,
			image: (path: string) => `/raw/${path}`,
		};
		for (const names of handfuls(propertiesOf(Document.prototype))) {
			const all = names.map((name) => `<form name="${name}"></form><img name="${name}">`).join('');
			const out = renderMarkdown(`${all}<a href="x.md">x</a>`, links);
			expect(out.replaceAll('<img>', ''), names.join()).toMatch(/^<a href="\/blob\/x\.md"[^>]*>x<\/a>$/);
		}
	});

	// Apart from the rest: where this fails it does so by never ending, and no
	// time limit of a test stops that.
	it('comes to an end when a field stands outside its form', () => {
		for (const name of ['firstChild', 'parentNode', 'nextSibling']) {
			expect(sanitized(`<form id="f"></form><input name="${name}" form="f">${OK}`)).toBe(OK);
		}
	});
});

describe('renderMarkdown shows a text it cannot render as it was typed', () => {
	afterEach(() => vi.unstubAllGlobals());

	it('escaped, line by line', () => {
		vi.spyOn(console, 'error').mockImplementation(() => {});
		class Broken {
			parseFromString(): Document {
				throw new TypeError('no such thing');
			}
		}
		vi.stubGlobal('DOMParser', Broken);
		const out = renderMarkdown('**a** <img src=x onerror="alert(1)">\n& <b>');
		vi.unstubAllGlobals();
		expect(out).toBe(
			'<p>**a** &lt;img src=x onerror=&quot;alert(1)&quot;&gt;<br>&amp; &lt;b&gt;</p>',
		);
		expect(console.error).toHaveBeenCalledOnce();
		vi.restoreAllMocks();
	});
});

describe('withHeadingIds', () => {
	afterEach(() => vi.unstubAllGlobals());

	it('leaves a text it cannot read as it is', () => {
		class Broken {
			parseFromString(): Document {
				throw new TypeError('no such thing');
			}
		}
		vi.stubGlobal('DOMParser', Broken);
		vi.spyOn(console, 'error').mockImplementation(() => {});
		expect(withHeadingIds('<h1>One</h1>')).toEqual({ html: '<h1>One</h1>', headings: [], places: new Map() });
		vi.restoreAllMocks();
	});
});

describe('what a text calls its places', () => {
	/** The ids of `content`, after a look that nothing else a page finds things by is left. */
	function idsOf(content: string): string[] {
		const body = new DOMParser().parseFromString(renderDocument(content).html, 'text/html').body;
		expect(body.querySelector('[name]')).toBeNull();
		return Array.from(body.querySelectorAll('[id]')).map((place) => place.id);
	}

	it('stays behind the prefix, on whatever element it was', () => {
		expect(idsOf('<a name="one"></a> <a id="two">2</a> <img id="three" src="/x.png">')).toEqual([
			'user-content-one', 'user-content-two', 'user-content-three',
		]);
		expect(idsOf('<div id="one">\n<span id="two">x</span>\n</div>\n\n<p id="three">y</p>')).toEqual([
			'user-content-one', 'user-content-two', 'user-content-three',
		]);
		expect(idsOf('<form id="body"><input name="getAttribute" id="before"></form>')).toEqual([
			'user-content-body',
		]);
	});

	it('gets the prefix once', () => {
		expect(idsOf('<a name="user-content-one"></a><a id="one"></a>')).toEqual(['user-content-one']);
	});

	it('is an id once, and the heading of that name has it', () => {
		expect(idsOf('<a name="usage"></a><a name="usage"></a>\n\n# Usage\n\n# Usage\n\n<a id="x"></a><b id="x"></b>'))
			.toEqual(['user-content-usage', 'user-content-usage-2', 'user-content-x']);
	});

	it('is dropped by a text whose links are not followed', () => {
		const out = renderMarkdown('<a name="one"></a><h2 id="two">x</h2><div id="three">y</div>');
		expect(out).not.toMatch(/\b(id|name)=|<span/);
	});

	it('leaves nothing that runs, whatever is in it', () => {
		const names = ['"><img src=x onerror=alert(1)>', '&quot;&gt;&lt;script&gt;', '<!--', ' ', '__proto__'];
		for (const name of names) {
			for (const tag of ['a', 'div', 'h2', 'svg', 'form', 'template']) {
				const { html } = renderDocument(`<${tag} id="${name}">x</${tag}>`);
				const body = new DOMParser().parseFromString(html, 'text/html').body;
				for (const place of Array.from(body.querySelectorAll('span'))) {
					expect(place.outerHTML).toMatch(/^<span id="user-content-[^"]*"><\/span>$/);
					place.remove();
				}
				for (const place of Array.from(body.querySelectorAll('[id]'))) {
					expect(place.id).toMatch(/^user-content-/);
				}
				expectInertTree(body, html);
			}
		}
	});

	it('is what it is in a browser, whatever the fields of a form are called', () => {
		vi.stubGlobal('DOMParser', NamingParser);
		for (const field of ['getAttribute', 'id', 'before', 'parentNode', 'attributes']) {
			const { html } = renderDocument(`<form id="there"><input name="${field}">ok</form>`);
			expect(html, field).toBe('<span id="user-content-there"></span>ok');
		}
		vi.unstubAllGlobals();
	});
});

describe('sanitizeHtml keeps legitimate markup', () => {
	it('keeps a safe link and marks it up', () => {
		const out = sanitized('<a href="https://example.com" title="t">safe</a>');
		expect(out).toContain('href="https://example.com"');
		expect(out).toContain('rel="nofollow noopener noreferrer"');
		expect(out).toContain('title="t"');
	});

	it('keeps relative, anchor and mailto targets', () => {
		expect(sanitized('<a href="/repo/issues">x</a>')).toContain('href="/repo/issues"');
		expect(sanitized('<a href="#section">x</a>')).toContain('href="#section"');
		expect(sanitized('<a href="./rel">x</a>')).toContain('href="./rel"');
		expect(sanitized('<a href="mailto:a@b.example">x</a>')).toContain('href="mailto:a@b.example"');
	});

	it('keeps images, code classes and table alignment', () => {
		expect(sanitized('<p><img src="/logo.png" alt="logo"></p>')).toContain('src="/logo.png"');
		expect(sanitized('<p><img src="mailto:a@b.example" alt="logo"></p>')).toBe('<p><img alt="logo"></p>');
		expect(sanitized('<pre><code class="language-rust">fn main(){}</code></pre>')).toContain(
			'class="language-rust"'
		);
		expect(sanitized('<table><tbody><tr><td align="right">1</td></tr></tbody></table>')).toContain(
			'align="right"'
		);
	});

	it('escapes text instead of dropping it when unwrapping', () => {
		const out = sanitized('<div>kept text</div>');
		expect(out).toContain('kept text');
	});

	it('renders ordinary markdown end to end', () => {
		const out = renderMarkdown('# Title\n\nSome **bold** and `code` and [a link](https://example.com).');
		expectInertMarkup(out);
		expect(out).toContain('<h1>Title</h1>');
		expect(out).toContain('<strong>bold</strong>');
		expect(out).toContain('<code>code</code>');
		expect(out).toContain('href="https://example.com"');
	});
});

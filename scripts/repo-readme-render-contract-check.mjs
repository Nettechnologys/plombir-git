#!/usr/bin/env node

import { readFileSync } from 'node:fs';
import path from 'node:path';
import { productionTsSource, tsFunctionBody } from './lib/ts-source.mjs';

// The repository page renders the README from a blob the backend hands over
// verbatim, so it is untrusted HTML input. It used to be rendered line by line
// by a page-local helper that escaped the text itself — safe, but not Markdown:
// fenced code came out as rules and paragraphs, and **bold** or `code` inside a
// list item stayed raw. It now goes through the shared renderMarkdown, which
// sanitizes what it renders, the same path the file view, issues and pull
// requests use. This contract holds the page to that path. The second
// argument, where the README's relative links lead (card_68a6f79c5fe4), is
// applied before the sanitizer, so it does not open a way around it. The page
// calls renderDocument, which gives the sanitized text the ids its links lead
// to, so renderDocument is held to the path as well.

const root = process.cwd();
const repoPagePath = path.join(root, 'web/src/routes/[owner]/[repo]/+page.svelte');
const repoPage = productionTsSource(readFileSync(repoPagePath, 'utf8'));

const markdown = productionTsSource(readFileSync(path.join(root, 'web/src/lib/utils/markdown.ts'), 'utf8'));

const failures = [];

if (!/import\s*\{[^}]*\brenderDocument\b[^}]*\}\s*from\s*['"]#lib\/utils\/markdown['"]/.test(repoPage)) {
  failures.push('Repository page must render the README with the shared renderDocument from #lib/utils/markdown');
}

const documentBody = tsFunctionBody(markdown, 'renderDocument');
if (documentBody === null || !/return\s+withHeadingIds\(\s*renderMarkdown\(\s*content\s*,/.test(documentBody)) {
  failures.push('renderDocument must return what renderMarkdown made of the content');
}

const markdownBody = tsFunctionBody(markdown, 'renderMarkdown');
if (markdownBody === null || !/return\s+sanitizeHtml\(/.test(markdownBody)) {
  failures.push('renderMarkdown must return what sanitizeHtml left of the content');
}

// It works on sanitized HTML and nothing sanitizes it afterwards.
const headingBody = tsFunctionBody(markdown, 'withHeadingIds');
const attributesSet = [...(headingBody ?? '').matchAll(/\.setAttribute\(\s*([^,]+),/g)].map((match) => match[1].trim());
if (attributesSet.length === 0 || attributesSet.some((name) => name !== "'id'" && name !== "'href'")) {
  failures.push(`withHeadingIds may set only id and href on sanitized HTML, it sets ${attributesSet.join(', ') || 'nothing'}`);
}

const htmlSinks = [...repoPage.matchAll(/\{@html\s+([^}]+)\}/g)].map((match) => match[1].trim());
for (const sink of htmlSinks) {
  if (sink !== 'renderedReadme.html') {
    failures.push(`Repository page injects {@html ${sink}}; only the sanitized renderedReadme.html may reach {@html}`);
  }
}
if (!htmlSinks.includes('renderedReadme.html')) {
  failures.push('Repository page must render the README through {@html renderedReadme.html}');
}

if (!/renderedReadme\s*=\s*\$derived\(\s*renderDocument\(\s*readmeContent\b/.test(repoPage)) {
  failures.push('renderedReadme must be derived from renderDocument(readmeContent)');
}

if (failures.length > 0) {
  console.error('Repository README render frontend/backend contract failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log('Repository README render frontend/backend contract ok');

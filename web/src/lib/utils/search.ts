/// Search utility functions.

/// Highlight all occurrences of `query` in `text` by wrapping them
/// in `<mark>` tags.  Returns HTML-safe (escaped) output.
/// Words are marked apart, and words in double quotes together, as the
/// server looks for them.
/// If `query` is empty or `text` is empty, returns the escaped text.
export function highlightText(text: string, query: string): string {
  if (!text || !query) return escapeHtml(text);

  const words = [...query.matchAll(/"([^"]*)"?|[^\s"]+/g)]
    .map(([word, phrase]) => (phrase ?? word).trim())
    .filter(Boolean);
  if (words.length === 0) return escapeHtml(text);

  // The words are looked for in the text itself: in the escaped one `amp` is
  // also a part of every `&`.
  const patterns = words.map(w => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  const regex = new RegExp(`(${patterns.join('|')})`, 'gi');

  // Splitting by a group keeps what it matched, at every odd place.
  return text.split(regex)
    .map((part, i) => (i % 2 ? `<mark class="search-highlight">${escapeHtml(part)}</mark>` : escapeHtml(part)))
    .join('');
}

export function escapeHtml(str: string): string {
  return str
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

import { goto } from '$app/navigation';

/// The part of a list that the address holds: which page, and which filter.
/// Both survive a reload and the back button, and a page is a link that opens
/// in another tab.

type Address = { readonly searchParams: Pick<URLSearchParams, 'get'> };

/// The page the address names, the first one when it names none.
export function pageNumber(url: Address): number {
  const value = url.searchParams.get('page') ?? '';
  const page = /^\d{1,9}$/.test(value) ? Number(value) : 1;
  return Math.max(page, 1);
}

/// The value of `name` in the address when it is a positive integer, else
/// `undefined`.
export function positiveIntParam(url: Address, name: string): number | undefined {
  const value = url.searchParams.get(name) ?? '';
  if (!/^\d{1,15}$/.test(value)) return undefined;
  const parsed = Number(value);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : undefined;
}

/// The value of `name` in the address when it is one of `known`, else the first
/// of them.
export function filterValue(url: Address, name: string, known: readonly string[]): string {
  const value = url.searchParams.get(name);
  return value !== null && known.includes(value) ? value : known[0];
}

/// The address of one page of the list at `path`. What is the default there is
/// left out, so that a list has one address, and so is every other parameter: a
/// form that `?new=1` opened is not to open again with the next page.
export function listHref(path: string, page = 1, filter: Record<string, string | undefined> = {}): string {
  const query = new URLSearchParams();
  for (const [name, value] of Object.entries(filter)) {
    if (value) query.set(name, value);
  }
  if (page > 1) query.set('page', String(page));
  const text = query.toString();
  return text ? `${path}?${text}` : path;
}

/// What the address asks for beside the place in a list. A page that is open
/// answers to that place itself, so whoever starts pages over goes by this.
export function queryBesideList(url: { readonly search: string }): string {
  const query = new URLSearchParams(url.search);
  query.delete('page');
  query.delete('state');
  return query.toString();
}

/// Leaves a page past the last one for the last, which is where the reader is
/// after the rows of the last page are gone. Says whether it did: the answer in
/// hand is then of no use, the next page has its own.
export async function leftForLastPage(
  page: number,
  answer: { pagination?: { total_pages?: number } } | undefined,
  href: (page: number) => string,
): Promise<boolean> {
  const last = Math.max(answer?.pagination?.total_pages ?? 1, 1);
  if (page <= last) return false;
  await goto(href(last), { replace: true, reset: false });
  return true;
}

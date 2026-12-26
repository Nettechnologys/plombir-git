/**
 * What names a version in a request: its `version_ref`, and the `version_id` the
 * server listed with it when that text names several builds of a gem.
 */
export type PackageVersionAddress = string | { version: string; version_id: number };

/** The two halves of a version's address: its path segment and the query after the path. */
export function packageVersionParts(address: PackageVersionAddress): { version: string; query: string } {
  return typeof address === 'string'
    ? { version: address, query: '' }
    : { version: address.version, query: `?version_id=${address.version_id}` };
}

/**
 * The `timeoutMs` of an operation that lasts as long as the storage it touches:
 * deleting an account, moving or forking a repository, a merge. The server finishes it whoever is
 * waiting, so giving up here would report a failure for something about to
 * succeed.
 */
export const NO_TIMEOUT = 0;

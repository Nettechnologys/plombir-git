/** A non-successful HTTP response, kept distinct from transport failures. */
export class ApiError extends Error {
	readonly status: number;
	readonly code: string | null;
	readonly requestId: string | null;
	/**
	 * A machine-readable qualifier the client acts on rather than shows:
	 * `sudo_required` asks for fresh proof; `session_revoked` rejects the session;
	 * `identity_conflict` rejects credentials naming different accounts.
	 */
	readonly reason: string | null;

	constructor(
		message: string,
		status: number,
		code: string | null = null,
		requestId: string | null = null,
		reason: string | null = null,
	) {
		super(message);
		this.name = 'ApiError';
		this.status = status;
		this.code = code;
		this.requestId = requestId;
		this.reason = reason;
	}
}

/**
 * Whether the server said that what was asked for is not there, or not there for
 * this reader: what a page still shows of it is to go. A server that is away or
 * broken says nothing of the kind, and neither does a proxy in front of it, whose
 * refusal has no `code`.
 */
export function isGone(error: unknown): boolean {
  return error instanceof ApiError && error.code !== null && [401, 403, 404].includes(error.status);
}

/** Whether the server refused because nobody is signed in: the session of the page has ended. */
export function isSignedOut(error: unknown): boolean {
  return error instanceof ApiError && error.status === 401;
}

/**
 * The refusal of an approval or a merge whose pull request got new commits after
 * the page was loaded. Nothing was done; the reader has to see the new ones.
 */
export function isHeadMoved(error: unknown): error is ApiError {
  return error instanceof ApiError && error.status === 409 && error.reason === 'head_moved';
}

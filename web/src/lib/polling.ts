import { ApiError } from '#lib/api/error';

/** How often a page asks how something the server does by itself is getting on. */
export const PROGRESS_POLL_MS = 3000;

/** The longest it waits when the server does not answer. */
export const LONGEST_POLL_MS = 30_000;

/** Nobody is told more by asking once more. */
function isRefusal(cause: unknown): boolean {
  return cause instanceof ApiError && [401, 403, 404].includes(cause.status);
}

/**
 * Calls `read` again and again, `PROGRESS_POLL_MS` after the last one ended, until
 * the function it returns is called. One read that fails says nothing: the server
 * may be starting again. From the second in a row on `onFailure` hears of each, and
 * the pauses grow. After a refusal it hears `isOver`, and nothing is asked any more.
 */
export function poll(
  read: () => Promise<unknown>,
  onFailure: (cause: unknown, isOver: boolean) => void,
): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let isOver = false;
  let failures = 0;
  const wait = () => {
    const pause = Math.min(PROGRESS_POLL_MS * 2 ** Math.max(0, failures - 1), LONGEST_POLL_MS);
    timer = setTimeout(async () => {
      try {
        await read();
        failures = 0;
      } catch (cause) {
        if (isOver) return;
        failures += 1;
        isOver = isRefusal(cause);
        if (isOver || failures > 1) onFailure(cause, isOver);
      }
      if (!isOver) wait();
    }, pause);
  };
  wait();
  return () => {
    isOver = true;
    clearTimeout(timer);
  };
}

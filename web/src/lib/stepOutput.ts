/** The line of a job's log that ends what an interrupted attempt has left in it. */
const INTERRUPTED = /^\[plombir-git\] Attempt \d+ was interrupted; .*$/gm;

/** The line that stands for the middle of a job's log that was too long. */
const OMITTED = /^\[plombir-git-runner\] \d+ bytes of the job log omitted here; .*(?:\n|$)/m;

/**
 * What the log of a job has of its step `number`: the lines below the one that
 * names the step (`▶ step 2/5: Tests`), up to a later step. Of the attempt that
 * runs now, and '' when the step is not in the log.
 *
 * Where the log leaves out its middle, the names of steps are left out with it:
 * what follows may be of another step, and is not shown as this one's.
 */
export function stepOutput(jobLog: string, number: number | null): string {
	if (number === null) return '';
	const attempt = jobLog.slice([...jobLog.matchAll(INTERRUPTED)].at(-1)?.index ?? 0);
	const own = new RegExp(`^▶ step ${number}/(\\d+): .*(?:\\n|$)`, 'm').exec(attempt);
	if (!own) return '';
	const total = Number(own[1]);
	const rest = attempt.slice(own.index + own[0].length);
	const later = [...rest.matchAll(new RegExp(`^▶ step (\\d+)/${total}: `, 'gm'))]
		.find((heading) => Number(heading[1]) > number);
	const output = later ? rest.slice(0, later.index) : rest;
	const omitted = OMITTED.exec(output);
	const nextIsNamed = number === total || Number(later?.[1]) === number + 1;
	return omitted && !nextIsNamed ? output.slice(0, omitted.index + omitted[0].length) : output;
}

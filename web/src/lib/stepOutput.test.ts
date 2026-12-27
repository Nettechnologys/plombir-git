import { describe, expect, it } from 'vitest';

import { stepOutput } from './stepOutput';

describe('the output of a step in the log of its job', () => {
	const log = [
		'service db: ready',
		'▶ step 1/12: Build — success',
		'built',
		'▶ step 2/12: Tests',
		'the first',
		'the second',
		'',
	].join('\n');

	it('is what stands between its heading and the next one', () => {
		expect(stepOutput(log, 1)).toBe('built\n');
		expect(stepOutput(log, 2)).toBe('the first\nthe second\n');
	});

	it('is empty for a step that is not there, and for all steps', () => {
		expect(stepOutput(log, 3)).toBe('');
		expect(stepOutput(log, 12)).toBe('');
		expect(stepOutput(log, null)).toBe('');
		expect(stepOutput('', 1)).toBe('');
	});

	it('ends where a later step is named, and where the names may be left out', () => {
		const omitted = '[plombir-git-runner] 512 bytes of the job log omitted here; each step keeps its own log whole\n';
		const cut = `▶ step 1/4: Build\nbuilt\n${omitted}of the second\n▶ step 3/4: Pack\npacked\n▶ step 4/4: Send\nsent\n`;
		expect(stepOutput(cut, 1)).toBe(`built\n${omitted}`);
		expect(stepOutput(cut, 2)).toBe('');
		expect(stepOutput(cut, 3)).toBe('packed\n');
		expect(stepOutput(cut, 4)).toBe('sent\n');

		// The middle left out is of the step itself.
		const long = `▶ step 1/2: Build\nbuilt\n${omitted}built too\n▶ step 2/2: Tests\ntested\n${omitted}tested too\n`;
		expect(stepOutput(long, 1)).toBe(`built\n${omitted}built too\n`);
		expect(stepOutput(long, 2)).toBe(`tested\n${omitted}tested too\n`);
		expect(stepOutput(`▶ step 1/3: Build\nbuilt\n${omitted}of any\n`, 1)).toBe(`built\n${omitted}`);
	});

	it('is that of the attempt that runs now', () => {
		const again = `${log}[plombir-git] Attempt 1 was interrupted; the job runs again from the start.\n▶ step 1/12: Build\nagain\n`;
		expect(stepOutput(again, 1)).toBe('again\n');
		expect(stepOutput(again, 2)).toBe('');
	});
});

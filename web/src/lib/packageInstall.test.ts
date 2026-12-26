import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import PackageListPage from '../routes/[owner]/[repo]/packages/[format]/+page.svelte';
import { packageInstallSnippet, packageInstallText } from './packageInstall';
import { setTestPage } from './test/app';
import { packages, resetTestClient } from './test/client';
import { element, renderComponent, type RenderedComponent } from './test/render';

const root = 'https://git.example.test/api/v1/repos/acme/tools/packages/rubygems';

function gem(version?: string): string {
	return packageInstallText(
		packageInstallSnippet({
			format: 'rubygems',
			owner: 'acme',
			repo: 'tools',
			name: 'widget',
			version,
			origin: 'https://git.example.test/',
		}),
	);
}

describe('the install command of a gem', () => {
	// `--source` is appended to the client's own sources, rubygems.org among
	// them, and a gem of the same name there was installed instead. The order
	// matters: `--clear-sources` behind `--source` clears that one too.
	it('names this registry and no other', () => {
		expect(gem()).toBe(`gem install widget --clear-sources --source ${root}`);
		expect(gem('1.2.0')).toBe(
			`gem install widget --version 1.2.0 --clear-sources --source ${root}`,
		);
	});
});

describe('the list of packages', () => {
	let rendered: RenderedComponent | undefined;

	beforeEach(() => {
		resetTestClient();
		packages.getFormat.mockResolvedValue({
			packages: [{ name: 'widget', latest_version: '1.2.0' }],
		});
	});

	afterEach(async () => {
		await rendered?.destroy();
		rendered = undefined;
	});

	it('says where the public dependencies of a gem come from', async () => {
		for (const [format, said] of [
			['rubygems', true],
			['npm', false],
		] as const) {
			setTestPage(`/acme/tools/packages/${format}`, { owner: 'acme', repo: 'tools', format });
			rendered = await renderComponent(PackageListPage);
			expect(element(rendered.container, '.install-section').textContent).toContain('widget');
			const text = rendered.container.textContent ?? '';
			expect(text.includes('--source https://rubygems.org'), format).toBe(said);
			await rendered.destroy();
			rendered = undefined;
		}
	});
});

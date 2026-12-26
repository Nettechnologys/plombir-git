import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const base = vi.hoisted(() => ({
	qs: vi.fn(() => ''),
	request: vi.fn(),
	withApiBase: vi.fn((path: string) => `/api/v1${path}`),
}));

vi.mock('./_base.svelte', () => base);

import VersionsPage from '../../routes/[owner]/[repo]/packages/[format]/[...name]/+page.svelte';
import en from '../i18n/translations/en.json';
import zhCN from '../i18n/translations/zh-CN.json';
import {
  buildPackageYankPayload,
  nextYankState,
  packageYankPath,
  type PackageVersionRef,
} from './packageYank';
import { packages } from './packages';
import { setTestPage } from '../test/app';
import {
	packages as routePackages,
	resetTestClient,
	repos,
} from '../test/client';
import { button, click, element, renderComponent, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

const liveVersion = { version: '1.2.3', is_yanked: false, files: [] };
const yankedVersion = { ...liveVersion, is_yanked: true };

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	// The write controls under test are offered to writers only (card_270a0a77fd79).
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'admin' });
	setTestPage('/acme/tools/packages/npm/widget', {
		owner: 'acme',
		repo: 'tools',
		format: 'npm',
		name: 'widget',
	});
	routePackages.get.mockResolvedValue({
		name: 'widget',
		description: 'A package',
		latest_version: '1.2.3',
		created_at: '2026-08-15T12:00:00Z',
	});
	routePackages.getVersions
		.mockResolvedValueOnce({ versions: [liveVersion] })
		.mockResolvedValue({ versions: [yankedVersion] });
	routePackages.downloadUrl.mockReturnValue('/download');
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

function versionRef(overrides: Partial<PackageVersionRef> = {}): PackageVersionRef {
  return { owner: 'acme', repo: 'tools', pkg_type: 'npm', pkg_name: 'widget', version: '1.2.3', ...overrides };
}

/**
 * What the network actually carries — `JSON.stringify` is what the client does
 * with the body, and it drops any key whose value is `undefined`.
 */
function wire(payload: unknown): Record<string, unknown> {
  return JSON.parse(JSON.stringify(payload));
}

describe('nextYankState', () => {
  it('withdraws a live version', () => {
    expect(nextYankState(false)).toBe(true);
  });

  it('restores a yanked one, which is the direction delete has no equivalent for', () => {
    expect(nextYankState(true)).toBe(false);
  });

  it('treats a version the server sent no flag for as live', () => {
    expect(nextYankState(undefined)).toBe(true);
  });
});

describe('buildPackageYankPayload', () => {
  it('sends the target state, not a direction', () => {
    expect(wire(buildPackageYankPayload(true))).toEqual({ yank: true });
  });

  it('sends `false` rather than omitting it, so unyank reaches the server', () => {
    const body = wire(buildPackageYankPayload(false));

    // `yank_version` deserializes `YankRequest { yank: bool }`; a body that
    // leaves the key out is a 422, not a no-op — and the audit action it picks
    // (`package.yank` vs `package.unyank`) is this field and nothing else.
    expect(body).toHaveProperty('yank');
    expect(body.yank).toBe(false);
  });
});

describe('packageYankPath', () => {
  it('addresses the PATCH endpoint the router mounts', () => {
    expect(packageYankPath(versionRef())).toBe('/repos/acme/tools/packages/npm/widget/1.2.3/yank');
  });

  it('encodes a scoped package name the way its sibling calls encode it', () => {
    const path = packageYankPath(versionRef({ pkg_name: '@acme/widget' }));

    expect(path).toBe('/repos/acme/tools/packages/npm/%40acme%2Fwidget/1.2.3/yank');
  });

  it('encodes a version with build metadata', () => {
    const path = packageYankPath(versionRef({ version: '1.0.0+build/1' }));

    expect(path).toBe('/repos/acme/tools/packages/npm/widget/1.0.0%2Bbuild%2F1/yank');
  });
});

describe('a build whose written version is another one\u2019s as well', () => {
  const version = { version: '1.0.0-java', version_id: 7 };

  it('is named by its id in every request for it', () => {
    const path = '/repos/acme/tools/packages/rubygems/widget/1.0.0-java';

    packages.getVersion('acme', 'tools', 'rubygems', 'widget', version);
    expect(base.request).toHaveBeenLastCalledWith(`${path}?version_id=7`);
    packages.delete('acme', 'tools', 'rubygems', 'widget', version);
    expect(base.request).toHaveBeenLastCalledWith(`${path}?version_id=7`, { method: 'DELETE' });
    packages.yank('acme', 'tools', 'rubygems', 'widget', version, true);
    expect(base.request).toHaveBeenLastCalledWith(
      `${path}/yank?version_id=7`,
      { method: 'PATCH', body: JSON.stringify({ yank: true }) },
    );
    packages.downloadUrl('acme', 'tools', 'rubygems', 'widget', version, 'widget-1.0.0-java.gem');
    expect(base.withApiBase).toHaveBeenLastCalledWith(
      `${path}/widget-1.0.0-java.gem?version_id=7`,
    );
  });

  it('does not take an id out of the text of a version', () => {
    expect(packageYankPath(versionRef({ version: '1.0.0?version_id=7' }))).toBe(
      '/repos/acme/tools/packages/npm/widget/1.0.0%3Fversion_id%3D7/yank',
    );
  });
});

describe('the yank control the version list actually renders', () => {
	it('is built by the client out of this module', () => {
		packages.yank('acme', 'tools', 'npm', 'widget', '1.2.3', true);

		expect(base.request).toHaveBeenCalledWith(
			'/repos/acme/tools/packages/npm/widget/1.2.3/yank',
			{ method: 'PATCH', body: JSON.stringify({ yank: true }) },
		);
	});

	it('builds a package file download through the API base', () => {
		packages.downloadUrl('acme', 'tools', 'npm', 'widget', '1.2.3', 'widget-1.2.3.tgz');

		expect(base.withApiBase).toHaveBeenCalledWith(
			'/repos/acme/tools/packages/npm/widget/1.2.3/widget-1.2.3.tgz',
		);
	});

	it('toggles the rendered version and keeps its yanked state visible', async () => {
		// `is_yanked` was declared on the response type and rendered nowhere: the
		// operator could not tell a withdrawn version from a live one, which is
		// half of why deleting was the only usable answer.
		rendered = await renderComponent(VersionsPage);
		await click(button(rendered.container, 'Yank'));

		expect(routePackages.yank).toHaveBeenCalledWith(
			'acme',
			'tools',
			'npm',
			'widget',
			'1.2.3',
			true,
		);
		expect(element(rendered.container, '.version-card').classList.contains('yanked')).toBe(true);
		expect(rendered.container.textContent).toContain('Yanked');
		expect(button(rendered.container, 'Unyank')).toBeTruthy();

		await click(button(rendered.container, 'Unyank'));
		expect(routePackages.yank).toHaveBeenLastCalledWith(
			'acme',
			'tools',
			'npm',
			'widget',
			'1.2.3',
			false,
		);
	});

	// Both builds are version 1.0.0. By number alone the page could not say which
	// one a click was about, and deleting either destroyed the files of both.
	it('addresses each platform build of a gem on its own', async () => {
		setTestPage('/acme/tools/packages/rubygems/widget', {
			owner: 'acme',
			repo: 'tools',
			format: 'rubygems',
			name: 'widget',
		});
		const builds = [
			{ version: '1.0.0', version_ref: '1.0.0', is_yanked: false, files: [] },
			{
				version: '1.0.0',
				version_ref: '1.0.0-java',
				is_yanked: false,
				files: [{ filename: 'widget-1.0.0-java.gem', size: 1 }],
			},
		];
		routePackages.getVersions.mockReset().mockResolvedValue({ versions: builds });
		rendered = await renderComponent(VersionsPage);

		const names = [...rendered.container.querySelectorAll('.version-name')];
		expect(names.map((name) => name.textContent)).toEqual(['v1.0.0', 'v1.0.0-java']);
		expect(routePackages.downloadUrl).toHaveBeenCalledWith(
			'acme',
			'tools',
			'rubygems',
			'widget',
			'1.0.0-java',
			'widget-1.0.0-java.gem',
		);

		const java = rendered.container.querySelectorAll('.version-card')[1] as HTMLElement;
		await click(button(java, 'Delete'));
		expect(rendered.container.querySelectorAll('.delete-confirm')).toHaveLength(1);
		await click(button(element(java, '.delete-confirm'), 'Delete'));
		expect(routePackages.delete).toHaveBeenCalledWith(
			'acme',
			'tools',
			'rubygems',
			'widget',
			'1.0.0-java',
		);
	});

	it('tells two builds with one written version apart by their ids', async () => {
		setTestPage('/acme/tools/packages/rubygems/widget', {
			owner: 'acme',
			repo: 'tools',
			format: 'rubygems',
			name: 'widget',
		});
		const builds = [
			{ version: '1.0.0-java', version_ref: '1.0.0-java', version_id: 6, is_yanked: false, files: [] },
			{ version: '1.0.0', version_ref: '1.0.0-java', version_id: 7, is_yanked: false, files: [] },
		];
		routePackages.getVersions.mockReset().mockResolvedValue({ versions: builds });
		rendered = await renderComponent(VersionsPage);

		const names = [...rendered.container.querySelectorAll('.version-name')];
		expect(names.map((name) => name.textContent)).toEqual([
			'v1.0.0-java (ID 6)',
			'v1.0.0-java (ID 7)',
		]);
		const java = rendered.container.querySelectorAll('.version-card')[1] as HTMLElement;
		await click(button(java, 'Delete'));
		expect(rendered.container.querySelectorAll('.delete-confirm')).toHaveLength(1);
		await click(button(element(java, '.delete-confirm'), 'Delete'));
		expect(routePackages.delete).toHaveBeenCalledWith('acme', 'tools', 'rubygems', 'widget', {
			version: '1.0.0-java',
			version_id: 7,
		});
	});

  // `resolveTranslation` returns the KEY when a catalog has no entry for it, so
  // a label nobody translated reaches the operator as the literal string
  // `packages.yanked`. A control that announces a version's state cannot be
  // allowed to announce it in dot-notation.
  it.each(['versions', 'yank', 'unyank', 'yanked', 'yank_hint', 'yanked_hint', 'delete_confirm'])(
    'has a real label in both catalogs: packages.%s',
    (key) => {
      expect(en.packages).toHaveProperty(key);
      expect(zhCN.packages).toHaveProperty(key);
    }
  );
});

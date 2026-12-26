import adapter from '@sveltejs/adapter-static';

// SvelteKit 3 no longer reads `svelte.config.js`: its options go to the
// `sveltekit(...)` Vite plugin, and the build refuses to start while that file
// exists. Both `vite.config.ts` and `vitest.config.ts` call the plugin, and the
// tests must compile the app with the same aliases, adapter and rune mode as the
// build, so the options live here once instead of in two copies that drift.
/** @type {import('@sveltejs/kit/vite').Config} */
const config = {
	compilerOptions: {
		runes: (/** @type {{ filename: string }} */ { filename }) => (filename.split(/[/\\]/).includes('node_modules') ? undefined : true)
	},
	adapter: adapter({
		pages: 'build',
		assets: 'build',
		fallback: 'index.html',
		// `.br` and `.gz` beside each file; the server picks what the browser takes.
		precompress: true,
		strict: true
	})
	// `src/lib` is reached as `#lib/…`, the subpath import declared in
	// `package.json` (Node's own `imports` field, which Vite and TypeScript
	// resolve). Kit 3 dropped the built-in `$lib`, and the `config.alias` that
	// kept it alive is deprecated, so nothing here names it any more.
};

export default config;

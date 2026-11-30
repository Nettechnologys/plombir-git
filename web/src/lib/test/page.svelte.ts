type TestPage = {
	data: Record<string, unknown>;
	params: Record<string, string>;
	route: { id: string | null };
	state: Record<string, unknown>;
	status: number;
	url: URL;
};

// `page` from `$app/state` is a rune object: a component that reads it
// re-renders when a field is replaced. The stand-in has to be one too, or a
// test that moves to another route after rendering sees the old one.
export const pageState: TestPage = $state({
	data: {},
	params: {},
	route: { id: null },
	state: {},
	status: 200,
	url: new URL('https://plombir-git.test/'),
});

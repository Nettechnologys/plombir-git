import { afterEach, describe, expect, it, vi } from 'vitest';

import { collaborators } from './collaborators';
import { orgs } from './orgs';
import { allowedUserLabel, buildUserRef } from './userRef';

describe('buildUserRef', () => {
  // card_0e74866642dd: an account may be called `12345`, and reading that as an
  // id let in the stranger who has that number.
  it('reads a bare run of digits as the name it may be', () => {
    expect(buildUserRef(' 12345 ')).toEqual({ username: '12345' });
    expect(buildUserRef('0')).toEqual({ username: '0' });
  });

  it('reads an id only where it is marked as one', () => {
    expect(buildUserRef(' #42 ')).toEqual({ user_id: 42 });
    expect(buildUserRef(42)).toEqual({ user_id: 42 });
  });

  it('rejects an id that is not a usable row key', () => {
    expect(buildUserRef('#0')).toBeNull();
    expect(buildUserRef(0)).toBeNull();
    expect(buildUserRef('#99999999999999999999')).toBeNull();
  });

  it('reads anything with an @ as an e-mail', () => {
    expect(buildUserRef(' zubrenok@example.com ')).toEqual({ email: 'zubrenok@example.com' });
  });

  it('reads everything else as a username — including one that looks numeric-ish', () => {
    expect(buildUserRef('Zubrenok')).toEqual({ username: 'Zubrenok' });
    expect(buildUserRef('-1')).toEqual({ username: '-1' });
    expect(buildUserRef('1.5')).toEqual({ username: '1.5' });
    expect(buildUserRef('#carol')).toEqual({ username: '#carol' });
  });

  it('refuses an empty field instead of sending a body that names nobody', () => {
    expect(buildUserRef('')).toBeNull();
    expect(buildUserRef('   ')).toBeNull();
  });
});

describe('the requests that hand out access', () => {
  afterEach(() => vi.unstubAllGlobals());

  it.each([
    ['a collaborator', (user: string) => collaborators.add('alice', 'demo', user, 'read')],
    ['an organization member', (user: string) => orgs.addMember('acme', user)],
    ['a team member', (user: string) => orgs.addTeamMember('acme', 7, user)],
  ])('name %s called 12345, not the account with that id', async (_what, add) => {
    const fetchMock = vi.fn().mockImplementation(() => Promise.resolve(new Response('{}')));
    vi.stubGlobal('fetch', fetchMock);

    await add('12345');

    const body = JSON.parse(fetchMock.mock.calls[0][1].body);
    expect(body.username).toBe('12345');
    expect(body).not.toHaveProperty('user_id');
  });
});

describe('allowedUserLabel', () => {
  it('writes an entry without an account back as an id, not as a name', () => {
    expect(allowedUserLabel({ user_id: 42, username: 'carol', display_name: null })).toBe('carol');
    expect(allowedUserLabel({ user_id: 42, username: null, display_name: null })).toBe('#42');
  });
});

import { request } from './_base.svelte';
import { repoPath } from './repoPath';

/** The reactions there are, in the order they are shown, by the names the API has for them. */
export const REACTIONS = {
  '+1': '👍',
  '-1': '👎',
  laugh: '😄',
  hooray: '🎉',
  confused: '😕',
  heart: '❤️',
  rocket: '🚀',
  eyes: '👀',
} as const;

export type ReactionContent = keyof typeof REACTIONS;

/** Everybody who gave a comment the same reaction, as the comment carries it. */
export interface ReactionSummary {
  content: ReactionContent;
  count: number;
  /** The first ten of them. */
  users: string[];
  /** The viewer's own, to take it back by. */
  viewer_reaction_id: number | null;
}

export interface Reaction {
  id: number;
  content: ReactionContent;
  author_id: number;
  author: string | null;
  created_at: string;
}

export type ReactionTarget = 'issues/comments' | 'pulls/comments';

function path(owner: string, repo: string, target: ReactionTarget, commentId: number): string {
  return `${repoPath(owner, repo)}/${target}/${commentId}/reactions`;
}

export const reactions = {
  /** One the viewer gave before is answered as it is. */
  add: (owner: string, repo: string, target: ReactionTarget, commentId: number, content: ReactionContent) =>
    request<Reaction>(path(owner, repo, target, commentId), {
      method: 'POST',
      body: JSON.stringify({ content }),
    }),

  remove: (owner: string, repo: string, target: ReactionTarget, commentId: number, id: number) =>
    request<void>(`${path(owner, repo, target, commentId)}/${id}`, { method: 'DELETE' }),
};

/** `given` after `viewer` has reacted with `reaction`. */
export function withReaction(given: ReactionSummary[], reaction: Pick<Reaction, 'id' | 'content'>, viewer: string): ReactionSummary[] {
  const known = given.find((summary) => summary.content === reaction.content);
  // Read again meanwhile: it is counted.
  if (known?.viewer_reaction_id === reaction.id) return given;
  const before = known ?? { content: reaction.content, count: 0, users: [], viewer_reaction_id: null };
  // Taken back and given again elsewhere: it is one of those counted.
  const now: ReactionSummary =
    before.viewer_reaction_id !== null
      ? { ...before, viewer_reaction_id: reaction.id }
      : {
          ...before,
          count: before.count + 1,
          users: before.count < 10 ? [...before.users, viewer] : before.users,
          viewer_reaction_id: reaction.id,
        };
  const order = Object.keys(REACTIONS);
  return [...given.filter((summary) => summary !== known), now].sort(
    (a, b) => order.indexOf(a.content) - order.indexOf(b.content),
  );
}

/** `given` after `viewer` has taken back the reaction `id`. */
export function withoutReaction(given: ReactionSummary[], id: number, viewer: string): ReactionSummary[] {
  return given
    .map((summary) =>
      summary.viewer_reaction_id === id
        ? {
            ...summary,
            count: summary.count - 1,
            users: summary.users.filter((user) => user !== viewer),
            viewer_reaction_id: null,
          }
        : summary,
    )
    .filter((summary) => summary.count > 0);
}

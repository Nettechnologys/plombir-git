import type { FileDiff } from './api/pulls';
import type { createT } from '#lib/i18n';

/** The message that stands for a patch the server left out, or nothing. */
export function omittedPatchNote(file: FileDiff, t: ReturnType<typeof createT>): string | null {
  if (!file.patch_omitted) return null;
  return file.patch_omitted === 'file_too_large'
    ? t('pulls.compare.file_too_large')
    : t('pulls.compare.diff_too_large');
}

/** A file that was not read has no line counts, and `+0 −0` would say that it has. */
export function hasLineCounts(file: FileDiff): boolean {
  return !file.patch_omitted || file.additions > 0 || file.deletions > 0;
}

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import CopyButtonHarness from '../test/CopyButtonHarness.svelte';
import { element, renderComponent, settle, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent;
const writeText = vi.fn();
const originalExecCommand = document.execCommand;
const copy = () => element<HTMLButtonElement>(rendered.container, '.copy-button');
const bubble = () => rendered.container.querySelector('.bubble');
const status = () => rendered.container.querySelector('[role="status"]');

beforeEach(async () => {
  writeText.mockReset().mockResolvedValue(undefined);
  vi.stubGlobal('navigator', { clipboard: { writeText } });
  document.execCommand = vi.fn(() => false);
  rendered = await renderComponent(CopyButtonHarness);
});
afterEach(async () => {
  vi.useRealTimers();
  await rendered?.destroy();
  vi.unstubAllGlobals();
  document.execCommand = originalExecCommand;
});

describe('copy button', () => {
  it('rests as an icon named by its label, with nothing announced', () => {
    expect(copy().getAttribute('aria-label')).toBe('Copy repository name');
    expect(copy().title).toBe('Copy repository name');
    expect(bubble()).toBeNull();
    expect(status()).toBeNull();
  });

  it('copies the value, confirms in place and returns to rest', async () => {
    vi.useFakeTimers();
    copy().click();
    await settle();
    expect(writeText).toHaveBeenCalledWith('alice/demo');
    expect(copy().classList.contains('copied')).toBe(true);
    expect(copy().getAttribute('aria-label')).toBe('Copied');
    expect(bubble()?.textContent).toBe('Copied');
    expect(status()?.textContent?.trim()).toBe('Copied');
    vi.advanceTimersByTime(1600);
    await settle();
    expect(copy().classList.contains('copied')).toBe(false);
    expect(copy().getAttribute('aria-label')).toBe('Copy repository name');
    expect(bubble()).toBeNull();
    expect(status()).toBeNull();
  });

  it('does not follow the link or row it sits in', async () => {
    copy().click();
    await settle();
    expect(element(rendered.container, 'output').textContent).toBe('0');
  });

  it('says so when the copy failed instead of showing a tick', async () => {
    writeText.mockRejectedValueOnce(new Error('denied'));
    copy().click();
    await settle();
    expect(copy().classList.contains('copied')).toBe(false);
    expect(copy().classList.contains('failed')).toBe(true);
    expect(bubble()).toBeNull();
    expect(status()?.textContent).toContain('Copying failed');
  });

  it('drops the confirmation when the value it copied is replaced', async () => {
    copy().click();
    await settle();
    expect(copy().classList.contains('copied')).toBe(true);
    element<HTMLButtonElement>(rendered.container, '.replace').click();
    await settle();
    expect(copy().classList.contains('copied')).toBe(false);
    expect(bubble()).toBeNull();
  });
});

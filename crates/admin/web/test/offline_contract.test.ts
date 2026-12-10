import { describe, expect, it } from 'vitest';

const sourceFiles = import.meta.glob<string>(
  ['../index.html', '../src/**/*.ts', '../src/**/*.vue'],
  { query: '?raw', import: 'default', eager: true },
);

describe('Admin WebUI v2 offline & security contracts', () => {
  it('contains zero inline HTML event handlers and zero external CDN tags', () => {
    const entries = Object.entries(sourceFiles);
    expect(entries.length).toBeGreaterThan(20);

    const forbiddenHandlers = ['onclick=', 'onchange=', 'onsubmit='];
    const externalTagRe = /<(script|link)[^>]+https?:\/\//i;

    for (const [file, content] of entries) {
      const lower = content.toLowerCase();
      for (const h of forbiddenHandlers) {
        expect(lower.includes(h), `inline handler ${h} in ${file}`).toBe(false);
      }
      expect(externalTagRe.test(content), `external CDN tag in ${file}`).toBe(false);
    }
  });
});

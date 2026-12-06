import { existsSync, readdirSync } from 'node:fs';
import path from 'node:path';
import type { Page } from '@playwright/test';
import { test, expect } from '../fixtures/test';

test.use({ locale: 'en-US', timezoneId: 'America/New_York' });

const ACHIEVEMENTS = '/customizations/achievements';
const REPO_ROOT = path.join(__dirname, '..', '..');

/**
 * DEV-2887: the e2e server runs the production registry at the real wall
 * clock, so no Coming-soon window is open and no page links the teaser
 * script. cja-build names the served artifact /assets/achievement-teaser.<hash>.js
 * (first 8 hex of the built JS's sha256) and writes it under the build
 * script out dir: <build-root>/debug/build/<pkg>/<hash>/out/cja-assets (the
 * shared build-dir layout; the legacy per-target layout drops the <pkg>
 * level). Collect candidates from every build root we might have used,
 * then let the SERVER pick: only the running binary's compile-time
 * manifest routes its own hash (stale or sibling-worktree candidates
 * 404), so a 200 with a JS content type is proof we load the bits under
 * test.
 */
async function servedTeaserUrl(page: Page): Promise<string> {
  const roots = [
    process.env.CARGO_BUILD_BUILD_DIR,
    path.join(REPO_ROOT, 'target'),
    path.join(process.env.HOME ?? '', '.cache', 'cargo-builds'),
  ].filter((root): root is string => Boolean(root && existsSync(root)));
  const candidates = new Set<string>();
  // Depth-tolerant walk: matches both build/<pkg>/<hash>/out/cja-assets
  // and the legacy build/<pkg>-<hash>/out/cja-assets layout.
  const collect = (dir: string, depth: number): void => {
    if (depth > 4 || !existsSync(dir)) return;
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      if (entry.name === 'cja-assets') {
        for (const file of readdirSync(path.join(dir, entry.name))) {
          if (/^achievement-teaser\.[0-9a-f]{8}\.js$/.test(file)) candidates.add(`/assets/${file}`);
        }
      } else {
        collect(path.join(dir, entry.name), depth + 1);
      }
    }
  };
  for (const root of roots) {
    collect(path.join(root, 'debug', 'build'), 1);
  }
  for (const url of candidates) {
    const response = await page.request.get(url);
    if (response.ok() && (response.headers()['content-type'] ?? '').includes('text/javascript')) {
      return url;
    }
  }
  throw new Error(`no served achievement-teaser.js (candidates: ${[...candidates].join(' ') || 'none'})`);
}

/**
 * The three countdown bands at a fixed clock: 2027-01-19T17:00:00Z — one
 * day into the real Jan 18-22 teaser window and exactly 3 days before
 * RELEASE_JAN_22 (1800637200), so the first band is the real production
 * instant. Expected strings are pinned for en-US / America/New_York.
 */
test('coming-soon countdown upgrades to friendly local time', async ({ page }) => {
  await page.clock.setFixedTime(Date.UTC(2027, 0, 19, 17, 0, 0));
  await page.goto(ACHIEVEMENTS);

  const bands: Array<[until: number, expected: string]> = [
    [1_800_637_200, 'Unlocks Fri, Jan 22, 12 PM · in 3 days'],
    [1_800_396_000, 'Unlocks Tue, Jan 19, 5 PM · in 5 hours'],
    [1_800_378_720, 'Unlocks Tue, Jan 19, 12 PM · in 12 minutes'],
  ];
  await page.evaluate((untils) => {
    const host = document.querySelector('main .page')!;
    const fixture = document.createElement('div');
    fixture.dataset.fixture = 'dev2887';
    for (const until of untils) {
      const time = document.createElement('time');
      time.className = 'cz-coming-countdown';
      time.dataset.countdownUntil = String(until);
      time.textContent = 'Unlocks (server fallback)';
      fixture.appendChild(time);
    }
    host.appendChild(fixture);
  }, bands.map(([until]) => until));

  await page.addScriptTag({ url: await servedTeaserUrl(page) });

  const rows = page.locator('[data-fixture="dev2887"] time.cz-coming-countdown');
  await expect(rows).toHaveCount(3);
  for (const [index, [, expected]] of bands.entries()) {
    await expect(rows.nth(index)).toHaveText(expected);
  }
});

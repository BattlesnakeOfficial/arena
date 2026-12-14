import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

// The signed-in "Your Snakes" rail links each snake with an active-season
// entry to that entry's page, where its rating trajectory lives.
test('Your Snakes rail links a joined snake to its entry page', async ({ authenticatedPage: page }, testInfo) => {
  const snakeName = `Rail Link Snake ${Date.now()}`;
  await page.goto('/battlesnakes/new');
  await page.getByLabel('Name').fill(snakeName);
  await page.getByLabel('URL').fill('https://example.com/rail-link');
  await page.getByLabel('Visibility').selectOption('public');
  await page.getByRole('button', { name: 'Create Battlesnake' }).click();

  const [{ leaderboard_id: leaderboardId }] = await query<{ leaderboard_id: string }>(
    "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
  );
  const ladder = `/leaderboards/${leaderboardId}`;
  const entryUrl = new RegExp(`${ladder}/entries/[0-9a-f-]{36}$`);
  await page.goto(ladder);
  await page.getByRole('button', { name: 'Join' }).click();

  const yourSnakes = page
    .locator('aside.rail .block')
    .filter({ has: page.getByRole('heading', { name: 'Your Snakes' }) });
  const link = yourSnakes.getByRole('link', { name: snakeName });
  await expect(link).toHaveAttribute('href', entryUrl);

  // Review evidence: the rail at rest on a phone, and hovered on desktop,
  // in both themes.
  const views = [
    { shot: 'rail-375', width: 375, height: 812, hover: false },
    { shot: 'rail-1280-hover', width: 1280, height: 900, hover: true },
  ];
  for (const { shot, width, height, hover } of views) {
    await page.setViewportSize({ width, height });
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme }); // before goto: the theme resolves pre-paint
      await page.goto(ladder);
      await link.scrollIntoViewIfNeeded();
      if (hover) await link.hover();
      const name = `${shot}-${scheme}`;
      const path = testInfo.outputPath(`${name}.png`);
      await page.screenshot({ path });
      await testInfo.attach(name, { path, contentType: 'image/png' });
    }
  }
  await page.emulateMedia({ colorScheme: 'light' }); // don't leak emulation into later tests

  await link.click();
  await expect(page).toHaveURL(entryUrl);
  await expect(page.getByRole('heading', { level: 1, name: snakeName })).toBeVisible();
});

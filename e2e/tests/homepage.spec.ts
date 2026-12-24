import { test, expect } from '../fixtures/test';
import { query, registerFixtureEntries } from '../fixtures/db';

test.describe('Homepage - Authenticated User', () => {
  test('displays user info when logged in', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.route('https://example.com/avatar.png', route => route.fulfill({
      contentType: 'image/png',
      body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M/wHwAF/gL+XbK3AAAAAElFTkSuQmCC', 'base64'),
    }));
    await authenticatedPage.goto('/');

    // No display name set yet, so the welcome falls back to the GitHub login
    await expect(authenticatedPage.getByText(`Welcome, ${mockUser.login}!`)).toBeVisible();

    // User's avatar is displayed (decorative img in the welcome band)
    const avatar = authenticatedPage.locator('.welcome-avatar');
    await expect(avatar).toBeVisible();
    await expect.poll(() => avatar.locator('img').evaluate((image: HTMLImageElement) => image.naturalWidth)).toBeGreaterThan(0);
  });

  test('greets the user by display name once one is set', async ({ authenticatedPage, mockUser }) => {
    const displayName = `Display ${mockUser.login}`;
    await query('UPDATE users SET display_name = $1 WHERE username = $2', [displayName, mockUser.login]);

    await authenticatedPage.goto('/');

    await expect(authenticatedPage.getByText(`Welcome, ${displayName}!`)).toBeVisible();
    await expect(authenticatedPage.getByText(`Welcome, ${mockUser.login}!`)).toHaveCount(0);
    await expect(authenticatedPage.locator('.nav-user-name')).toHaveText(displayName);
  });

  test('shows navigation links for authenticated users', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/');

    // Profile link is visible
    await expect(authenticatedPage.getByRole('link', { name: 'Profile' })).toBeVisible();

    // Both snake directories are in the nav. Scoped to the nav (and exact) so
    // they don't match the homepage's own "My snakes" CTA.
    const nav = authenticatedPage.locator('nav.site-nav');
    await expect(nav.getByRole('link', { name: 'My Snakes', exact: true })).toBeVisible();
    await expect(nav.getByRole('link', { name: 'Snakes', exact: true })).toBeVisible();

    // Logout link is visible
    await expect(authenticatedPage.getByRole('link', { name: 'Logout' })).toBeVisible();
  });

  test('shows the public snakes link but not My Snakes when anonymous', async ({ page }) => {
    await page.goto('/');

    const nav = page.locator('nav.site-nav');
    await expect(nav.getByRole('link', { name: 'Snakes', exact: true })).toBeVisible();
    await expect(nav.getByRole('link', { name: 'My Snakes', exact: true })).toHaveCount(0);
  });

  test('does not show login link when authenticated', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/');

    // Sign-in link should NOT be visible anywhere for authenticated users
    await expect(authenticatedPage.getByRole('link', { name: 'Sign in', exact: true })).not.toBeVisible();
  });
});

test.describe('Homepage - calm surfaces', () => {
  test('no recent-games strip, rail is capped, live dot is solid', async ({ page, authenticatedPage }) => {
    const snakeName = `Home Ticker Snake ${Date.now()}`;

    // Seed enough activity (12 games) to overflow the 8-item feed cap on the
    // featured home leaderboard ("Standard 11x11" is the first active board).
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/home-ticker');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    const [snake] = await query<{ battlesnake_id: string }>(
      'SELECT battlesnake_id FROM battlesnakes WHERE name = $1',
      [snakeName]
    );
    const [leaderboard] = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const [entry] = await query<{ leaderboard_entry_id: string }>(
      `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
       VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2) RETURNING leaderboard_entry_id`,
      [leaderboard.leaderboard_id, snake.battlesnake_id]
    );
    await registerFixtureEntries();
    for (let i = 0; i < 12; i++) {
      const [game] = await query<{ game_id: string }>(
        `INSERT INTO games (board_size, game_type, status)
         VALUES ('11x11', 'Standard', 'finished') RETURNING game_id`
      );
      const [lg] = await query<{ leaderboard_game_id: string }>(
        `INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id)
         VALUES ($1, $2, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1)) RETURNING leaderboard_game_id`,
        [leaderboard.leaderboard_id, game.game_id]
      );
      // A consistent public pair: public_score_after −
      // (public_mu_before − 3·public_sigma_before) = +2.25 per game. The
      // legacy display_score_change (+1.5) must never reach the page.
      await query(
        `INSERT INTO leaderboard_game_results
           (leaderboard_game_id, leaderboard_entry_id, placement,
            mu_before, mu_after, sigma_before, sigma_after, display_score_change,
            public_mu_before, public_sigma_before, public_mu_after, public_sigma_after,
            public_score_after, public_sequence)
         VALUES ($1, $2, 1, 25, 25.5, 8.333, 8.333, 1.5,
                 $3::float8 + 1.5, 0.5, $3::float8 + 2.25, 0, $3::float8 + 2.25, $4::bigint)`,
        [lg.leaderboard_game_id, entry.leaderboard_entry_id, 25 + 2.25 * i, i + 1]
      );
    }

    // Anonymous visit: rail renders logged-out
    await page.goto('/');

    // Feed is capped at 8: 12 seeded games produce exactly 8 rail rows.
    await expect(page.locator('.rail .feed li')).toHaveCount(8);
    // Each row's delta is derived from the public audit pair, not the
    // legacy column.
    const ours = page.locator('.rail .feed li', { hasText: snakeName });
    await expect(ours.first().locator('.delta.up')).toHaveText('+2.25');
    await expect(ours.filter({ hasText: '+1.50' })).toHaveCount(0);

    // The recent-games ticker strip was removed; activity exists, so its
    // absence isn't just the empty-feed branch.
    await expect(page.locator('.home .strip')).toHaveCount(0);

    // The live dot is still present but no longer pulses
    await expect(page.locator('.live-dot').first()).toBeVisible();
    const dotAnim = await page.$eval('.live-dot', (el) => getComputedStyle(el).animationName);
    expect(dotAnim).toBe('none');

    // Served stylesheet no longer carries the removed animations
    const href = await page.locator('link[rel="stylesheet"]').last().getAttribute('href');
    expect(href).toMatch(/^\/assets\/arena\.[0-9a-f]{8}\.css$/);
    const stylesheet = await page.request.get(href!);
    expect(stylesheet.status()).toBe(200);
    expect(stylesheet.headers()['content-type']).toContain('text/css');
    const css = await stylesheet.text();
    expect(css).not.toContain('home-ticker');
    expect(css).not.toContain('@keyframes pulse');
  });
});

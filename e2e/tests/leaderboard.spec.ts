import { test, expect, createMockUser } from '../fixtures/test';
import { query, registerFixtureEntries } from '../fixtures/db';

test.describe('Leaderboard Pages', () => {
  test('one score determines rank and matchmaking', async ({ page }) => {
    await page.goto('/leaderboards/scoring');
    const boosts = page.locator('#rating-boosts');
    await expect(boosts).toContainText('One score determines both rank and matchmaking');
    await expect(boosts).toContainText('0.03 for the next 25 rated games');
    await expect(page.locator('#live-and-public')).toHaveCount(0);
  });
  test('live standings refresh when an in-progress game finishes', async ({ authenticatedPage }, testInfo) => {
    testInfo.setTimeout(50_000);
    const name = `Live Refresh LB ${testInfo.workerIndex} ${Date.now()}`;
    let leaderboardId: string | undefined;
    let gameId: string | undefined;

    try {
      const [leaderboard] = await query<{ leaderboard_id: string }>(
        'INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id',
        [name]
      );
      leaderboardId = leaderboard.leaderboard_id;
      const [game] = await query<{ game_id: string }>(
        `INSERT INTO games (board_size, game_type, status)
         VALUES ('11x11', 'Standard', 'running') RETURNING game_id`
      );
      gameId = game.game_id;
      await query(
        `INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id)
         VALUES ($1, $2, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1))`,
        [leaderboardId, gameId]
      );

      await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);
      const inProgress = authenticatedPage.locator('.stat').filter({ hasText: /^In progress/ });
      await expect(inProgress.locator('.live')).toHaveText('1');
      await expect(authenticatedPage.locator('[data-live-page-refresh]')).toHaveCount(1);

      await query("UPDATE games SET status = 'finished' WHERE game_id = $1", [gameId]);
      await expect(inProgress.locator('.live')).toHaveText('0', { timeout: 40_000 });
      await expect(authenticatedPage.locator('[data-live-page-refresh]')).toHaveCount(0);
    } finally {
      if (leaderboardId) await query('DELETE FROM leaderboards WHERE leaderboard_id = $1', [leaderboardId]);
      if (gameId) await query('DELETE FROM games WHERE game_id = $1', [gameId]);
    }
  });

  test('leaderboard list page renders all seeded game modes', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/leaderboards');

    await expect(authenticatedPage.getByRole('heading', { name: 'Leaderboards' })).toBeVisible();
    // The seed migration creates "Standard 11x11"
    const seededLeaderboard = authenticatedPage.locator('tr', { hasText: 'Standard 11x11' });
    await expect(seededLeaderboard.getByText('Standard 11x11')).toBeVisible();
    await expect(seededLeaderboard.getByText('Active')).toBeVisible();
    await expect(authenticatedPage.getByRole('link', { name: 'Royale 11x11' })).toBeVisible();
    await expect(authenticatedPage.getByRole('link', { name: 'Duels 11x11' })).toBeVisible();
    await expect(authenticatedPage.getByRole('link', { name: 'Constrictor 11x11' })).toBeVisible();
  });

  test('leaderboard detail page shows rankings and placement sections', async ({ authenticatedPage }) => {
    // Get the seeded leaderboard ID
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    expect(leaderboards.length).toBe(1);
    const leaderboardId = leaderboards[0].leaderboard_id;

    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);

    await expect(authenticatedPage.getByRole('heading', { name: 'Standard 11x11' })).toBeVisible();
    // Stat band replaces the old "Rankings" heading in the redesign
    await expect(authenticatedPage.getByText('Ranked snakes')).toBeVisible();
    // With no participants, should show the minimum games message
    await expect(authenticatedPage.getByText(/Minimum: 10 games/)).toBeVisible();
  });

  test('can join a leaderboard with a public snake', async ({ authenticatedPage }) => {
    const snakeName = `LB Join Snake ${Date.now()}`;

    // Create a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-join');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Get the seeded leaderboard
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Visit leaderboard detail page
    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);

    // Should see the "Your Snakes" section with the join form
    await expect(authenticatedPage.getByRole('heading', { name: 'Your Snakes' })).toBeVisible();

    // Select the snake and join
    await authenticatedPage.getByRole('button', { name: 'Join' }).click();

    // After joining, should see the snake listed as Active, with feedback
    await expect(authenticatedPage.getByRole('cell', { name: snakeName })).toBeVisible();
    await expect(authenticatedPage.getByText('Active')).toBeVisible();
    await expect(
      authenticatedPage.locator('.flash-message[data-flash-type="success"]')
    ).toContainText('matchmaking rotation');

    // Flash messages are functional motion — they must still animate
    const flashAnim = await authenticatedPage.$eval(
      '.flash-message[data-flash-type="success"]',
      (el) => getComputedStyle(el).animationName
    );
    expect(flashAnim).toContain('flash-in');
  });

  test('recent games rail caps at 8 entries', async ({ authenticatedPage }) => {
    const snakeName = `LB Feed Snake ${Date.now()}`;

    // Create a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-feed');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Seed 12 finished games so the feed overflows the 8-item cap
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
      // The feed derives its delta from the public audit pair.
      await query(
        `INSERT INTO leaderboard_game_results
           (leaderboard_game_id, leaderboard_entry_id, placement,
            mu_before, mu_after, sigma_before, sigma_after, display_score_change,
            public_mu_before, public_sigma_before, public_mu_after, public_sigma_after,
            public_score_after, public_sequence)
         VALUES ($1, $2, 1, 25, 25.5, 8.333, 8.333, 1.5,
                 $3::float8, 0, $3::float8 + 1.5, 0, $3::float8 + 1.5, $4::bigint)`,
        [lg.leaderboard_game_id, entry.leaderboard_entry_id, 25 + 1.5 * i, i + 1]
      );
    }

    await authenticatedPage.goto(`/leaderboards/${leaderboard.leaderboard_id}`);

    // Scope to the "Recent games" rail block; the rail's "Top eaters" block
    // also renders a ul.feed
    const block = authenticatedPage.locator('.rail .block', {
      has: authenticatedPage.getByRole('heading', { name: 'Recent games' }),
    });
    await expect(block.locator('ul.feed li')).toHaveCount(8);
  });

  test('resuming a health-paused snake clears its failure streak', async ({
    authenticatedPage,
  }) => {
    const snakeName = `LB Health Snake ${Date.now()}`;

    // Create a public battlesnake and join the seeded leaderboard
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-health');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;
    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);
    await authenticatedPage.getByRole('button', { name: 'Join' }).click();
    await expect(authenticatedPage.getByRole('cell', { name: snakeName })).toBeVisible();

    // Simulate the health sweeper pulling the entry after 3 failed probes
    const snakes = await query<{ battlesnake_id: string }>(
      'SELECT battlesnake_id FROM battlesnakes WHERE name = $1',
      [snakeName]
    );
    const snakeId = snakes[0].battlesnake_id;
    await query(
      `UPDATE leaderboard_registrations
       SET disabled_at = NOW(), disabled_reason = 'health',
           health_consecutive_failures = 3,
           health_last_failure = 'POST /move (turn 0): request timed out'
       WHERE battlesnake_id = $1`,
      [snakeId]
    );

    // The rail names the auto-pause instead of a generic "Paused"
    await authenticatedPage.reload();
    await expect(authenticatedPage.getByText('Auto-paused')).toBeVisible();

    // Resume from the rail — must clear the sweeper's failure streak too,
    // otherwise the next sweep instantly re-pauses the snake
    await authenticatedPage.getByRole('button', { name: `Resume ${snakeName}` }).click();
    await expect(authenticatedPage.getByText('Active')).toBeVisible();
    await expect(
      authenticatedPage.locator('.flash-message[data-flash-type="success"]')
    ).toContainText('matchmaking rotation');

    const health = await query<{
      health_consecutive_failures: number;
      health_last_failure: string | null;
    }>(
      `SELECT health_consecutive_failures, health_last_failure
       FROM leaderboard_registrations WHERE battlesnake_id = $1`,
      [snakeId]
    );
    expect(health[0].health_consecutive_failures).toBe(0);
    expect(health[0].health_last_failure).toBeNull();
  });

  test('can pause and resume a snake in a leaderboard', async ({ authenticatedPage }) => {
    const snakeName = `LB Pause Snake ${Date.now()}`;

    // Create a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-pause');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Get the seeded leaderboard
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Join the leaderboard
    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);
    await authenticatedPage.getByRole('button', { name: 'Join' }).click();
    await expect(authenticatedPage.getByRole('cell', { name: snakeName })).toBeVisible();

    // Pause the snake
    await authenticatedPage.getByRole('button', { name: 'Pause' }).click();
    await expect(authenticatedPage.getByText('Paused')).toBeVisible();

    // Resume the snake
    await authenticatedPage.getByRole('button', { name: 'Resume' }).click();
    await expect(authenticatedPage.getByText('Active')).toBeVisible();
  });

  test('private snakes can join leaderboard', async ({ authenticatedPage }) => {
    const snakeName = `LB Private Snake ${Date.now()}`;

    // Create a private battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-private');
    await authenticatedPage.getByLabel('Visibility').selectOption('private');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Get the seeded leaderboard
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Visit leaderboard detail page - private snake should appear in the join dropdown
    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);

    // Visibility only controls directory/search listing, not leaderboard entry —
    // the owner's private snake is joinable just like a public one.
    const joinSelect = authenticatedPage.locator('select[name="battlesnake_id"]');
    await expect(joinSelect.locator('option', { hasText: snakeName })).toHaveCount(1);

    await authenticatedPage.getByRole('button', { name: 'Join' }).click();

    await expect(
      authenticatedPage.locator('.flash-message[data-flash-type="success"]')
    ).toContainText('matchmaking rotation');
  });

  test('placement entries show games remaining', async ({ authenticatedPage }) => {
    const snakeName = `LB Placement Snake ${Date.now()}`;

    // Create a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/lb-placement');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Get leaderboard and snake IDs
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Join via UI
    await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);
    await authenticatedPage.getByRole('button', { name: 'Join' }).click();

    // The snake should appear in the "In Placement" section (0 games played)
    await expect(authenticatedPage.getByRole('heading', { name: 'In Placement' })).toBeVisible();
    await expect(authenticatedPage.getByRole('cell', { name: snakeName })).toBeVisible();
    // Games remaining should be 10 (MIN_GAMES_FOR_RANKING - 0 games played)
    await expect(authenticatedPage.getByRole('cell', { name: '10', exact: true })).toBeVisible();
  });

  test('the scoring guide is one click from the leaderboard pages', async ({ authenticatedPage }) => {
    const guideLink = authenticatedPage.getByRole('link', { name: 'How scoring works' });
    const h1 = authenticatedPage.getByRole('heading', { level: 1, name: 'How scoring works' });

    await authenticatedPage.goto('/leaderboards');
    await guideLink.click();
    await expect(h1).toBeVisible();
    await expect(authenticatedPage).toHaveTitle(/How scoring works/);
    // Scope text assertions to the guide container: "μ - 3σ" appears in several
    // paragraphs of the copy, so a page-level getByText would strict-mode-fail.
    const guide = authenticatedPage.getByTestId('scoring-guide');
    await expect(guide).toContainText('μ - 3σ');
    await expect(guide).toContainText('Weng-Lin');

    const [leaderboard] = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    await authenticatedPage.goto(`/leaderboards/${leaderboard.leaderboard_id}`);
    await guideLink.click();
    await expect(h1).toBeVisible();

    await authenticatedPage.goto('/rankings');
    await guideLink.click();
    await expect(h1).toBeVisible();

    await authenticatedPage.getByRole('link', { name: 'See the leaderboards' }).click();
    await expect(authenticatedPage).toHaveURL('/leaderboards');
    await expect(authenticatedPage.getByRole('heading', { name: 'Leaderboards' })).toBeVisible();
  });
});

test.describe('Leaderboard API', () => {
  test('GET /api/leaderboards returns leaderboard list', async ({ authenticatedPage }) => {
    const response = await authenticatedPage.request.get('/api/leaderboards');
    expect(response.status()).toBe(200);

    const leaderboards = await response.json();
    expect(Array.isArray(leaderboards)).toBe(true);
    expect(leaderboards.length).toBeGreaterThanOrEqual(1);

    // The seeded leaderboard should be present
    const standard = leaderboards.find((lb: { name: string }) => lb.name === 'Standard 11x11');
    expect(standard).toBeDefined();
    expect(standard.active).toBe(true);
    expect(standard).toMatchObject({ game_type: 'Standard', board_size: '11x11', match_size: 4 });
    expect(leaderboards.find((lb: { name: string }) => lb.name === 'Royale 11x11'))
      .toMatchObject({ game_type: 'Royale', board_size: '11x11', match_size: 4 });
    expect(leaderboards.find((lb: { name: string }) => lb.name === 'Duels 11x11'))
      .toMatchObject({ game_type: 'Standard', board_size: '11x11', match_size: 2 });
    expect(leaderboards.find((lb: { name: string }) => lb.name === 'Constrictor 11x11'))
      .toMatchObject({ game_type: 'Constrictor', board_size: '11x11', match_size: 4 });
  });

  test('GET /api/leaderboards/:id/rankings returns rankings', async ({ authenticatedPage }) => {
    // Get the seeded leaderboard
    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    const response = await authenticatedPage.request.get(`/api/leaderboards/${leaderboardId}/rankings`);
    expect(response.status()).toBe(200);

    const data = await response.json();
    expect(data.leaderboard_id).toBe(leaderboardId);
    expect(data.leaderboard_name).toBe('Standard 11x11');
    expect(data.min_games).toBe(10);
    expect(Array.isArray(data.ranked)).toBe(true);
    expect(Array.isArray(data.placement)).toBe(true);
  });

  test('POST /api/leaderboards/:id/entries opts in a snake', async ({ authenticatedPage }) => {
    const snakeName = `API LB Snake ${Date.now()}`;

    // Create a public battlesnake via UI
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/api-lb');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Get snake and leaderboard IDs
    const snakes = await query<{ battlesnake_id: string }>(
      "SELECT battlesnake_id FROM battlesnakes WHERE name = $1",
      [snakeName]
    );
    const snakeId = snakes[0].battlesnake_id;

    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Opt-in via API
    const response = await authenticatedPage.request.post(`/api/leaderboards/${leaderboardId}/entries`, {
      data: { battlesnake_id: snakeId }
    });

    expect(response.status()).toBe(201);
    const entry = await response.json();
    expect(entry.battlesnake_id).toBe(snakeId);
    // display_score repeats the fresh entry's public score (prior μ − 3σ).
    const [stored] = await query<{ public_score: number }>(
      'SELECT public_score FROM leaderboard_entries WHERE leaderboard_entry_id = $1',
      [entry.leaderboard_entry_id]
    );
    expect(entry.display_score).toBe(stored.public_score);
    expect(entry.games_played).toBe(0);
    expect(entry.active).toBe(true);
  });

  test('DELETE /api/leaderboards/:id/entries/:battlesnake_id pauses a snake', async ({ authenticatedPage }) => {
    const snakeName = `API LB Delete Snake ${Date.now()}`;

    // Create a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/api-lb-delete');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    const snakes = await query<{ battlesnake_id: string }>(
      "SELECT battlesnake_id FROM battlesnakes WHERE name = $1",
      [snakeName]
    );
    const snakeId = snakes[0].battlesnake_id;

    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Opt-in first
    const optInResponse = await authenticatedPage.request.post(`/api/leaderboards/${leaderboardId}/entries`, {
      data: { battlesnake_id: snakeId }
    });
    expect(optInResponse.status()).toBe(201);

    // Opt-out (pause) via DELETE
    const deleteResponse = await authenticatedPage.request.delete(
      `/api/leaderboards/${leaderboardId}/entries/${snakeId}`
    );
    expect(deleteResponse.status()).toBe(204);

    // Verify the entry is now disabled in the database
    const entries = await query<{ disabled_at: string | null }>(
      "SELECT disabled_at FROM leaderboard_registrations WHERE leaderboard_id = $1 AND battlesnake_id = $2",
      [leaderboardId, snakeId]
    );
    expect(entries.length).toBe(1);
    expect(entries[0].disabled_at).not.toBeNull();
  });

  test('can opt-in a private snake via API', async ({ authenticatedPage }) => {
    const snakeName = `API LB Private Snake ${Date.now()}`;

    // Create a private battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/api-lb-private');
    await authenticatedPage.getByLabel('Visibility').selectOption('private');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    const snakes = await query<{ battlesnake_id: string }>(
      "SELECT battlesnake_id FROM battlesnakes WHERE name = $1",
      [snakeName]
    );
    const snakeId = snakes[0].battlesnake_id;

    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    const response = await authenticatedPage.request.post(`/api/leaderboards/${leaderboardId}/entries`, {
      data: { battlesnake_id: snakeId }
    });

    expect(response.status()).toBe(201);
    const body = await response.json();
    expect(body.battlesnake_id).toBe(snakeId);
    expect(body.active).toBe(true);
  });

  test('cannot opt-in another user\'s snake via API', async ({ authenticatedPage, loginAsUser }) => {
    const snakeName = `API LB Other Snake ${Date.now()}`;

    // First user creates a public battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(snakeName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/api-lb-other');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    const snakes = await query<{ battlesnake_id: string }>(
      "SELECT battlesnake_id FROM battlesnakes WHERE name = $1",
      [snakeName]
    );
    const snakeId = snakes[0].battlesnake_id;

    const leaderboards = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'"
    );
    const leaderboardId = leaderboards[0].leaderboard_id;

    // Logout and login as second user
    await authenticatedPage.goto('/auth/logout');
    const secondUser = createMockUser('lb_other_user');
    await loginAsUser(authenticatedPage, secondUser);

    // Try to opt-in first user's snake
    const response = await authenticatedPage.request.post(`/api/leaderboards/${leaderboardId}/entries`, {
      data: { battlesnake_id: snakeId }
    });

    expect(response.status()).toBe(403);
  });

  test('GET /api/leaderboards/:id/rankings returns 404 for non-existent leaderboard', async ({ authenticatedPage }) => {
    const fakeId = '00000000-0000-0000-0000-000000000000';
    const response = await authenticatedPage.request.get(`/api/leaderboards/${fakeId}/rankings`);
    expect(response.status()).toBe(404);
  });
});

test.describe('Country flags', () => {
  test('ranked rows show the owner country flag', async ({ authenticatedPage }) => {
    const stamp = `${Date.now()}_${Math.floor(Math.random() * 10000)}`;
    const [board] = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
    );
    const users = await query<{ user_id: string }>(
      `INSERT INTO users (username, display_name, country)
       VALUES ($1, 'Flag Owner GB', 'GB'), ($2, 'No Flag Owner', '')
       RETURNING user_id`,
      [`flag-owner-gb-${stamp}`, `no-flag-owner-${stamp}`],
    );
    const [gbOwner, plainOwner] = users;
    try {
      const owners = [
        { user: gbOwner, name: `Flag Snake GB ${stamp}`, score: 30 },
        { user: plainOwner, name: `No Flag Snake ${stamp}`, score: 20 },
      ];
      for (const { user, name, score } of owners) {
        const [snake] = await query<{ battlesnake_id: string }>(
          `INSERT INTO battlesnakes (user_id, name, url, visibility)
           VALUES ($1, $2, 'https://example.com', 'private') RETURNING battlesnake_id`,
          [user.user_id, name],
        );
        await query(
          `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
           VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, 10, $3, 0, $3)`,
          [board.leaderboard_id, snake.battlesnake_id, score],
        );
        await registerFixtureEntries();
      }

      await authenticatedPage.goto(`/leaderboards/${board.leaderboard_id}`);

      // Owner with a country: flag badge next to the owner link.
      const gbRow = authenticatedPage.locator('tbody tr').filter({ hasText: 'Flag Owner GB' });
      await expect(gbRow.getByRole('link', { name: 'Flag Owner GB' })).toBeVisible();
      await expect(gbRow.locator('img.flag')).toHaveAttribute('alt', 'United Kingdom flag');

      // Owner without a country: no flag in that row (anchored to the
      // row's visible owner link, so an empty board can't fake a pass).
      const plainRow = authenticatedPage.locator('tbody tr').filter({ hasText: 'No Flag Owner' });
      await expect(plainRow.getByRole('link', { name: 'No Flag Owner' })).toBeVisible();
      await expect(plainRow.locator('img.flag')).toHaveCount(0);
    } finally {
      await query('DELETE FROM users WHERE user_id = ANY($1::uuid[])', [
        [gbOwner.user_id, plainOwner.user_id],
      ]);
    }
  });
});

test.describe('League seasons', () => {
  test('season picker switches to a past season with frozen standings, leavers included', async ({ authenticatedPage }) => {
    const stamp = `${Date.now()}_${Math.floor(Math.random() * 10000)}`;
    const [league] = await query<{ leaderboard_id: string }>(
      "INSERT INTO leaderboards (name, game_type) VALUES ($1, 'Standard') RETURNING leaderboard_id",
      [`Seasons LB ${stamp}`],
    );
    const leaderboardId = league.leaderboard_id;
    const [owner] = await query<{ user_id: string }>(
      `INSERT INTO users (username) VALUES ($1) RETURNING user_id`,
      [`season-owner-${stamp}`],
    );
    try {
      // Preseason ends; a past "Autumn" season and a live "Winter" season follow.
      await query(
        `UPDATE leaderboard_seasons
         SET starts_at = now() - interval '60 days', ends_at = now() - interval '30 days'
         WHERE leaderboard_id = $1`,
        [leaderboardId],
      );
      const [autumn] = await query<{ season_id: string }>(
        `INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at, ends_at)
         VALUES ($1, 'Autumn', now() - interval '30 days', now() - interval '1 day') RETURNING season_id`,
        [leaderboardId],
      );
      const [winter] = await query<{ season_id: string }>(
        `INSERT INTO leaderboard_seasons (leaderboard_id, name, starts_at)
         VALUES ($1, 'Winter', now() - interval '1 day') RETURNING season_id`,
        [leaderboardId],
      );

      const snakes: Record<string, string> = {};
      for (const name of [`Stayer ${stamp}`, `Leaver ${stamp}`, `Winter Snake ${stamp}`]) {
        const [snake] = await query<{ battlesnake_id: string }>(
          `INSERT INTO battlesnakes (user_id, name, url, visibility)
           VALUES ($1, $2, 'https://example.com', 'public') RETURNING battlesnake_id`,
          [owner.user_id, name],
        );
        snakes[name] = snake.battlesnake_id;
        await query(
          `INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id, disabled_at)
           VALUES ($1, $2, $3)`,
          [leaderboardId, snake.battlesnake_id, name.startsWith('Leaver') ? new Date() : null],
        );
      }
      for (const [name, season, score] of [
        [`Stayer ${stamp}`, autumn.season_id, 30],
        [`Leaver ${stamp}`, autumn.season_id, 20],
        [`Winter Snake ${stamp}`, winter.season_id, 25],
      ] as const) {
        await query(
          `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
           VALUES ($1, $2, $3, 10, $4, 0, $4)`,
          [leaderboardId, season, snakes[name], score],
        );
      }

      await authenticatedPage.goto(`/leaderboards/${leaderboardId}`);
      const picker = authenticatedPage.getByRole('navigation', { name: 'Seasons' });
      await expect(picker.getByText('Preseason')).toBeVisible();
      await expect(picker.getByRole('link', { name: 'Autumn' })).toBeVisible();
      await expect(picker.locator('[aria-current="page"]')).toHaveText('Winter');

      // Default: the live season's standings.
      const rows = authenticatedPage.locator('tbody tr');
      await expect(rows.filter({ hasText: `Winter Snake ${stamp}` })).toHaveCount(1);
      await expect(rows.filter({ hasText: `Stayer ${stamp}` })).toHaveCount(0);

      await picker.getByRole('link', { name: 'Autumn' }).click();
      await expect(authenticatedPage).toHaveURL((url) => url.searchParams.get('season') === autumn.season_id);
      await expect(picker.locator('[aria-current="page"]')).toHaveText('Autumn');
      await expect(rows.filter({ hasText: `Stayer ${stamp}` })).toHaveCount(1);
      await expect(rows.filter({ hasText: `Leaver ${stamp}` })).toHaveCount(1);
      await expect(rows.filter({ hasText: `Winter Snake ${stamp}` })).toHaveCount(0);
      await expect(authenticatedPage.getByText('This season has ended — see the live standings in')).toBeVisible();
    } finally {
      await query('DELETE FROM leaderboards WHERE leaderboard_id = $1', [leaderboardId]);
      await query('DELETE FROM users WHERE user_id = $1', [owner.user_id]);
    }
  });
});

test.describe('Rating trajectory hover (DEV-3072)', () => {
  // hasTouch enables page.touchscreen; pinned locale/timezone make the
  // Intl-formatted tooltip text deterministic.
  test.use({ hasTouch: true, locale: 'en-US', timezoneId: 'America/New_York' });

  // Raw INSERTs on the seeded 'Standard 11x11' ladder: unique user, PRIVATE
  // snake (visibility defaults to 'public' and a public seed snake
  // strict-mode-breaks other specs' locators), raw entry,
  // registerFixtureEntries(), then 3 games mirroring the server test —
  // Store public snapshots in application order with stale legacy scores.
  async function seedTrajectoryEntry(extra: [string, number][] = []) {
    const stamp = `${Date.now()}_${Math.floor(Math.random() * 10000)}`;
    const [board] = await query<{ leaderboard_id: string }>(
      "SELECT leaderboard_id FROM leaderboards WHERE name = 'Standard 11x11'",
    );
    const [user] = await query<{ user_id: string }>(
      `INSERT INTO users (username) VALUES ($1) RETURNING user_id`,
      [`traj-owner-${stamp}`],
    );
    const [snake] = await query<{ battlesnake_id: string }>(
      `INSERT INTO battlesnakes (user_id, name, url, visibility)
       VALUES ($1, $2, 'https://example.com', 'private') RETURNING battlesnake_id`,
      [user.user_id, `Trajectory Snake ${stamp}`],
    );
    const [entry] = await query<{ leaderboard_entry_id: string }>(
      `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
       VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, 10, 27, 0, 26)
       RETURNING leaderboard_entry_id`,
      [board.leaderboard_id, snake.battlesnake_id],
    );
    await registerFixtureEntries();
    const gameIds: string[] = [];
    for (const [created_at, mu] of [
      ['2026-12-05 08:15:00+00', 25],
      ['2026-12-07 12:00:00+00', 26],
      ['2026-12-09 14:05:00+00', 27],
      ...extra,
    ] as const) {
      const [game] = await query<{ game_id: string }>(
        `INSERT INTO games (board_size, game_type, status)
         VALUES ('11x11', 'Standard', 'finished') RETURNING game_id`,
      );
      gameIds.push(game.game_id);
      const [lbGame] = await query<{ leaderboard_game_id: string }>(
        `INSERT INTO leaderboard_games (leaderboard_id, game_id, season_id, created_at)
         VALUES ($1, $2, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $3::timestamptz)
         RETURNING leaderboard_game_id`,
        [board.leaderboard_id, game.game_id, created_at],
      );
      await query(
        `INSERT INTO leaderboard_game_results
           (leaderboard_game_id, leaderboard_entry_id, placement,
            mu_before, mu_after, sigma_before, sigma_after, display_score_change, created_at, public_sequence, public_score_after,
            public_mu_before, public_sigma_before, public_mu_after, public_sigma_after)
         VALUES ($1, $2, 1, $3, $3, 0.0, 0.0, 0.0, $4::timestamptz,
                 (SELECT count(*) + 1 FROM leaderboard_game_results WHERE leaderboard_entry_id = $2),
                 $3::float8 - 1.0,
                 $3::float8 - 1.0, 0, $3::float8 - 1.0, 0)`,
        [lbGame.leaderboard_game_id, entry.leaderboard_entry_id, mu, created_at],
      );
    }
    return {
      leaderboardId: board.leaderboard_id,
      entryId: entry.leaderboard_entry_id,
      snakeId: snake.battlesnake_id,
      userId: user.user_id,
      gameIds,
    };
  }

  // DELETE FROM users cascades battlesnakes → leaderboard_entries →
  // leaderboard_game_results and → leaderboard_registrations; DELETE FROM
  // games by the tracked ids cascades leaderboard_games. Neither delete
  // can touch another spec's rows.
  async function cleanup(userId: string, gameIds: string[]) {
    await query('DELETE FROM users WHERE user_id = $1::uuid', [userId]);
    await query('DELETE FROM games WHERE game_id = ANY($1::uuid[])', [gameIds]);
  }

  test('hover shows a crosshair and timestamp + the public rating', async ({ page }) => {
    const seed = await seedTrajectoryEntry();
    try {
      await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
      const chart = page.locator('svg.rating-chart');
      await expect(chart).toBeVisible();
      await chart.scrollIntoViewIfNeeded(); // mouse.move does not auto-scroll
      const box = await chart.boundingBox();
      const tip = page.locator('.trajectory-tip');
      const crosshair = page.locator('.rating-chart .crosshair');

      // 0.9 of the svg width → viewBox x ≈ 558 → nearest plotted game is
      // the last. A vertical SVG <line> has a zero-width geometry box
      // (getBoundingClientRect excludes stroke), so toBeVisible() can never
      // pass for the crosshair — assert the state the JS controls instead:
      // the snapped x attributes and the display toggle.
      await page.mouse.move(box!.x + box!.width * 0.9, box!.y + box!.height / 2);
      await expect(tip).toBeVisible();
      await expect(tip).toContainText('Dec 9, 9:05 AM'); // 14:05 UTC → 9:05 AM ET
      await expect(tip).toContainText('Public rating 26.00');
      await expect(tip).not.toContainText('Live rating');
      await expect(crosshair).toHaveAttribute('x1', '600');
      await expect(crosshair).toHaveAttribute('x2', '600');
      await expect(crosshair).not.toHaveCSS('display', 'none');

      // Left edge → the first game.
      await page.mouse.move(box!.x + box!.width * 0.05, box!.y + box!.height / 2);
      await expect(tip).toContainText('Dec 5, 3:15 AM');
      await expect(tip).toContainText('Public rating 24.00');
      await expect(crosshair).toHaveAttribute('x1', '40');

      // Off the chart → hidden (pointerleave for a mouse pointer).
      await page.mouse.move(box!.x + 10, box!.y - 30);
      await expect(tip).toBeHidden();
      await expect(crosshair).toHaveCSS('display', 'none');
    } finally {
      await cleanup(seed.userId, seed.gameIds);
    }
  });

  test('touch tap leaves a readable, contained sticky tooltip', async ({ page }) => {
    const seed = await seedTrajectoryEntry();
    try {
      await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
      const chart = page.locator('svg.rating-chart');
      await chart.scrollIntoViewIfNeeded();
      const box = await chart.boundingBox();
      const tip = page.locator('.trajectory-tip');

      await page.touchscreen.tap(box!.x + box!.width * 0.9, box!.y + box!.height / 2);
      await expect(tip).toBeVisible();
      await expect(tip).toContainText('Dec 9, 9:05 AM');
      // The flip keeps the tooltip inside the chart container even when the
      // tap lands near the right edge (the first show measures a real
      // offsetWidth, per the show() contract).
      const tipBox = await tip.boundingBox();
      expect(tipBox!.x + tipBox!.width).toBeLessThanOrEqual(box!.x + box!.width + 1);

      // Tap the section heading (outside .rating-chart-container) to dismiss.
      const heading = page.getByRole('heading', { name: 'Rating Trajectory' });
      await heading.scrollIntoViewIfNeeded();
      const hbox = await heading.boundingBox();
      await page.touchscreen.tap(hbox!.x + 10, hbox!.y + 5);
      await expect(tip).toBeHidden();
    } finally {
      await cleanup(seed.userId, seed.gameIds);
    }
  });

  test.describe('without JavaScript', () => {
    test.use({ javaScriptEnabled: false });

    test('chart renders exactly as server-rendered, no crosshair or tooltip', async ({ page }) => {
      const seed = await seedTrajectoryEntry();
      try {
        await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
        await expect(page.locator('svg.rating-chart polyline.line')).toHaveCount(1);
        await expect(page.locator('.trajectory-tip')).toHaveCount(0);
        await expect(page.locator('.rating-chart .crosshair')).toHaveCount(0);
      } finally {
        await cleanup(seed.userId, seed.gameIds);
      }
    });
  });

  // 375px phone geometry: the tooltip (~180px wide) no longer fits beside
  // the pointer everywhere — mid-chart, neither the right placement nor
  // the left flip fits, so the tooltip has to clear the pointer
  // vertically instead of clamping to left = 0 on top of it (the r1
  // review fix).
  test.describe('phone viewport (375x812)', () => {
    test.use({ viewport: { width: 375, height: 812 } });

    test('version tick selects noon only in the bottom tap strip', async ({ page }, testInfo) => {
      const seed = await seedTrajectoryEntry(Array.from({ length: 30 }, (_, i) => [
        new Date(Date.UTC(2026, 11, 7, 12, (i + 1) * 4)).toISOString(), 26,
      ]));
      try {
        const label = '<release>&' + 'x'.repeat(54);
        await query(
          `INSERT INTO battlesnake_versions (battlesnake_id, version, first_seen_at)
           VALUES ($1, 'base', '2026-12-04 00:00+00'), ($1, $2, '2026-12-06 00:00+00')`,
          [seed.snakeId, label],
        );
        await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
        const chart = page.locator('svg.rating-chart');
        await chart.evaluate(el => el.scrollIntoView({ block: 'center' }));
        const marker = chart.locator('g.version-marker');
        const title = `Version ${label} · Dec 7 12:00 UTC`;
        await expect(marker).toHaveAccessibleName(title);
        await expect(marker).toHaveAttribute('data-index', '1');
        const pos = await marker.locator('line').evaluate((el: SVGLineElement) => {
          const ctm = el.getScreenCTM()!;
          const point = (x: number, y: number) => new DOMPoint(x, y).matrixTransform(ctm);
          const { x, y } = point(el.x1.baseVal.value, 195);
          const { xs, points } = JSON.parse(document.getElementById('rating-trajectory-data')!.textContent!);
          const distances = xs.map((v: number) => Math.abs(point(v, 195).x - (x + 6)));
          return { x, y, control: point(0, 210).y - 40, noon: points[1][0],
            nearest: distances.indexOf(Math.min(...distances)), last: point(600, 195).x };
        });
        expect(pos.noon).toBe(Date.parse('2026-12-07T12:00Z') / 1000);
        expect(pos.nearest).toBeGreaterThan(1);
        const tip = page.locator('.trajectory-tip');
        const version = tip.locator('.tip-version');
        await page.mouse.move(pos.x, pos.control);
        await expect(version).toBeVisible();
        await expect(version).toHaveText(title);
        await page.mouse.move(1, 1);
        await expect(tip).toBeHidden();

        const tapTick = async () => {
          await page.touchscreen.tap(pos.x + 6, pos.y);
          await expect(version).toBeVisible();
          await expect(version).toHaveText(title);
          await expect(tip.locator('.tip-time')).toContainText('7:00 AM');
        };
        await tapTick();
        const box = (await chart.boundingBox())!;
        const popup = (await tip.boundingBox())!;
        expect(popup.x).toBeGreaterThanOrEqual(box.x - 1);
        expect(popup.x + popup.width).toBeLessThanOrEqual(box.x + box.width + 1);
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
        await page.touchscreen.tap(pos.x + 6, pos.control);
        await expect(tip).toBeVisible();
        await expect(tip.locator('.tip-time')).not.toContainText('7:00 AM');
        await expect(version).toBeHidden();
        await tapTick();
        const legend = page.locator('.rating-chart-legend');
        await expect(legend).toContainText('Version change');
        await expect(legend).toContainText('Version at start base');
        const active = (await tip.boundingBox())!;
        expect(active.y).toBeGreaterThanOrEqual(0);
        expect(active.y + active.height).toBeLessThanOrEqual((await legend.boundingBox())!.y);
        await testInfo.attach('trajectory-375', {
          body: await page.screenshot({ fullPage: false }), contentType: 'image/png',
        });
        await page.touchscreen.tap(pos.last, pos.y);
        await expect(tip).toBeVisible();
        await expect(version).toBeHidden();
        await page.touchscreen.tap(1, 1);
        await expect(tip).toBeHidden();
      } finally {
        await cleanup(seed.userId, seed.gameIds);
      }
    });

    test('mid-chart tap places the tooltip clear of the pointer', async ({ page }) => {
      const seed = await seedTrajectoryEntry();
      try {
        await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
        const chart = page.locator('svg.rating-chart');
        await chart.scrollIntoViewIfNeeded();
        const box = await chart.boundingBox();
        const tip = page.locator('.trajectory-tip');
        const crosshair = page.locator('.rating-chart .crosshair');

        // Half the chart width: pointer x ≈ 168px of a ~335px chart, inside
        // the band where the tooltip fits on neither side of the pointer.
        const tapX = box!.x + box!.width * 0.5;
        const tapY = box!.y + box!.height * 0.5;
        await page.touchscreen.tap(tapX, tapY);
        await expect(tip).toBeVisible();
        // 0.5 width → viewBox x ≈ 310 → nearest plotted game is the middle
        // one (Dec 7, 12:00 UTC).
        await expect(tip).toContainText('Dec 7, 7:00 AM');
        await expect(crosshair).toHaveAttribute('x1', '324.6');
        const tipBox = (await tip.boundingBox())!;
        const containerBox = (await page.locator('.rating-chart-container').boundingBox())!;
        // The tooltip stays inside the chart container...
        expect(tipBox.x).toBeGreaterThanOrEqual(containerBox.x - 1);
        expect(tipBox.y).toBeGreaterThanOrEqual(containerBox.y - 1);
        expect(tipBox.x + tipBox.width).toBeLessThanOrEqual(containerBox.x + containerBox.width + 1);
        expect(tipBox.y + tipBox.height).toBeLessThanOrEqual(containerBox.y + containerBox.height + 1);
        // ...and the tap point itself is outside the tooltip box, so the
        // finger (and the crosshair it reads) is never covered.
        const pointInsideBox =
          tapX >= tipBox.x &&
          tapX <= tipBox.x + tipBox.width &&
          tapY >= tipBox.y &&
          tapY <= tipBox.y + tipBox.height;
        expect(pointInsideBox).toBe(false);
      } finally {
        await cleanup(seed.userId, seed.gameIds);
      }
    });

    test('near-edge tap stays contained at 375px', async ({ page }) => {
      const seed = await seedTrajectoryEntry();
      try {
        await page.goto(`/leaderboards/${seed.leaderboardId}/entries/${seed.entryId}`);
        const chart = page.locator('svg.rating-chart');
        await chart.scrollIntoViewIfNeeded();
        const box = await chart.boundingBox();
        const tip = page.locator('.trajectory-tip');

        // 0.9 width: the left flip still applies at 375px, and the
        // tooltip must stay contained by the chart.
        await page.touchscreen.tap(box!.x + box!.width * 0.9, box!.y + box!.height / 2);
        await expect(tip).toBeVisible();
        await expect(tip).toContainText('Dec 9, 9:05 AM');
        const tipBox = (await tip.boundingBox())!;
        expect(tipBox.x + tipBox.width).toBeLessThanOrEqual(box!.x + box!.width + 1);
      } finally {
        await cleanup(seed.userId, seed.gameIds);
      }
    });
  });
});

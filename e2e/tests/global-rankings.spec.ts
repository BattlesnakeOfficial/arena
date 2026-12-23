import { test, expect } from '../fixtures/test';
import { query, registerFixtureEntries } from '../fixtures/db';
import { mkdirSync } from 'node:fs';

async function emptyBoard() {
  const [board, other] = await query<{ leaderboard_id: string; season_id: string; name: string }>(
    `SELECT a.* FROM global_active_boards() a
     WHERE NOT EXISTS (SELECT 1 FROM leaderboard_entries le WHERE le.season_id=a.season_id)
     ORDER BY a.name LIMIT 2`,
  );
  expect(other).toBeDefined();
  return { ...board, missing: other.name };
}

async function checkOwners(id: string, count: number) {
  const [row] = await query<{ n: number }>(
    'SELECT count(DISTINCT user_id)::int AS n FROM global_board_field(10) WHERE leaderboard_id=$1', [id],
  );
  expect(row.n).toBe(count);
}

async function capture(page: import('@playwright/test').Page, name: string) {
  const directory = process.env.ARENA_CAPTURE_RANKING_SCREENSHOTS;
  if (!directory) return;
  mkdirSync(directory, { recursive: true });
  await page.screenshot({ path: `${directory}/${name}.png`, fullPage: true });
}

async function findRankingRow(page: import('@playwright/test').Page, profile: string) {
  await page.goto('/rankings');
  for (;;) {
    const row = page.locator('table.global-rankings tr').filter({ has: page.locator(`a[href="${profile}"]`) });
    if (await row.count()) return row;
    const next = page.getByRole('link', { name: 'Next ›', exact: true });
    if (!(await next.count())) throw new Error(`Player missing from rankings: ${profile}`);
    await next.click();
  }
}

test('rankings, profile and committed score changes are public', async ({ authenticatedPage, mockUser, page }) => {
  const [owner] = await query<{ user_id: string }>(
    'SELECT user_id FROM users WHERE username = $1', [mockUser.login],
  );
  const board = await emptyBoard();
  const [snake] = await query<{ battlesnake_id: string }>(
    `INSERT INTO battlesnakes (user_id, name, url, visibility)
     VALUES ($1, $2, 'https://example.com', 'private') RETURNING battlesnake_id`,
    [owner.user_id, `rating-${mockUser.id}`],
  );
  const rival = `rival-${mockUser.id}`;
  try {
    const profile = `/users/${mockUser.login}/${owner.user_id}`;
    await page.goto(profile);
    await expect(page.locator('.profile-rating strong')).toHaveText('Unranked');
    await capture(page, 'unranked-desktop');
    await page.setViewportSize({ width: 375, height: 812 });
    await expect(page.locator('.profile-rating p')).toHaveCSS('font-size', '16px');
    expect((await page.locator('.profile-rating a').boundingBox())?.height).toBeGreaterThanOrEqual(44);
    await capture(page, 'unranked-mobile');
    await page.setViewportSize({ width: 1280, height: 900 });

    await query(
      `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
       VALUES ($1, $3, $2, 10, 15, 0, 15)`, [board.leaderboard_id, snake.battlesnake_id, board.season_id],
    );
    await query(
      `WITH u AS (INSERT INTO users (username) VALUES ($1) RETURNING user_id),
       s AS (INSERT INTO battlesnakes (user_id,name,url,visibility)
       SELECT user_id,$1,'https://example.com','private' FROM u RETURNING battlesnake_id)
       INSERT INTO leaderboard_entries (leaderboard_id,season_id,battlesnake_id,games_played,display_score,public_sigma,public_mu)
       SELECT $2,$3,battlesnake_id,10,17,0,17 FROM s`, [rival, board.leaderboard_id, board.season_id],
    );
    await registerFixtureEntries();
    await checkOwners(board.leaderboard_id, 2);
    await page.goto(profile);
    const oldRating = await page.locator('.profile-rating strong').innerText();
    await expect(page.locator('.profile-rating')).toContainText('1 leaderboard');
    await capture(page, 'ranked-desktop');
    await page.setViewportSize({ width: 375, height: 812 });
    await expect(page.locator('.profile-rating p')).toHaveCSS('font-size', '16px');
    expect((await page.locator('.profile-rating a').boundingBox())?.height).toBeGreaterThanOrEqual(44);
    await capture(page, 'ranked-mobile');
    await page.setViewportSize({ width: 1280, height: 900 });

    let row = await findRankingRow(page, profile);
    await expect(page.getByRole('heading', { name: 'Global rankings' })).toBeVisible();
    const nav = page.locator('nav.site-nav a[href="/rankings"]');
    await expect(nav.first()).toBeVisible();
    await expect(row).toHaveCount(1);
    await expect(row.locator('td')).toHaveCount(4);
    await expect(row.locator('td.num')).toHaveText('1 board');
    await expect(row.locator('td.rating .total')).toHaveText(oldRating);
    expect(oldRating).toBe('0.0');
    await expect(row.locator('.avg')).toHaveCount(0);
    await expect(row.locator('.board-breakdown')).toContainText(`${board.name} 0.0`);

    await query(
      `UPDATE leaderboard_entries SET display_score = 20, public_sigma = 0, public_mu = 20
       WHERE battlesnake_id = $1 AND leaderboard_id = $2`,
      [snake.battlesnake_id, board.leaderboard_id],
    );
    row = await findRankingRow(page, profile);
    const newRating = await row.locator('td.rating .total').innerText();
    expect(newRating).toBe('100.0');
    const labels = await row.locator('.board-breakdown').innerText();
    await page.goto(profile);
    await expect(page.locator('.profile-rating strong')).toHaveText(newRating);
    await expect(page.locator('.profile-rating .board-breakdown')).toHaveText(labels);

    await page.setViewportSize({ width: 375, height: 812 });
    await page.goto('/rankings');
    await page.evaluate(() => document.fonts.ready);
    const widths = await page.evaluate(() => {
      const table = document.querySelector('table.global-rankings');
      return {
        document: document.documentElement.scrollWidth,
        table: table?.scrollWidth ?? 0,
        client: table?.clientWidth ?? 0,
        cells: Array.from(table?.querySelectorAll('tr:first-child th, tbody tr:first-child td') ?? [])
          .map((cell) => ({ text: cell.textContent?.trim(), width: cell.clientWidth, scroll: cell.scrollWidth })),
      };
    });
    expect(widths.document).toBeLessThanOrEqual(375);
    expect(widths.table, JSON.stringify(widths)).toBeLessThanOrEqual(widths.client);
  } finally {
    await query('DELETE FROM users WHERE username=$1', [rival]);
    await query('DELETE FROM battlesnakes WHERE battlesnake_id = $1', [snake.battlesnake_id]);
  }
});

test('rankings pages past fifty rows', async ({ page }) => {
  const prefix = `global_rank_${Date.now()}_${Math.floor(Math.random() * 10000)}`;
  const longLogin = `a${Date.now()}${Math.floor(Math.random() * 10000)}${'x'.repeat(39)}`.slice(0, 39);
  const longDisplayName = `A player with a deliberately long display name ${prefix}`;
  const board = await emptyBoard();
  try {
    await query(
      `WITH inserted_users AS (
         INSERT INTO users (username, display_name)
         SELECT CASE WHEN n = 1 THEN $3 ELSE $1 || '_' || n END,
                CASE WHEN n = 2 THEN $4 ELSE NULL END
         FROM generate_series(1, 55) n RETURNING user_id, username, display_name
       ), inserted_snakes AS (
         INSERT INTO battlesnakes (user_id, name, url, visibility)
         SELECT user_id, username, 'https://example.com', 'private' FROM inserted_users
         RETURNING battlesnake_id, user_id
       ), graded AS (
         SELECT battlesnake_id, CASE WHEN username=$3 OR display_name=$4 THEN 200
           WHEN username ~ '_(3|4|5|6|7|8|9|10)$' THEN 100 ELSE 50 END AS score
         FROM inserted_snakes JOIN inserted_users USING (user_id)
       )
       INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
       SELECT $2, $5, battlesnake_id, 10, score, 0, score FROM graded`,
      [prefix, board.leaderboard_id, longLogin, longDisplayName, board.season_id],
    );
    await registerFixtureEntries();
    await checkOwners(board.leaderboard_id, 55);
    await page.goto('/rankings');
    await capture(page, 'rankings-desktop');
    await page.setViewportSize({ width: 375, height: 812 });
    await page.reload();
    const leader = page.locator('table.global-rankings tbody tr').filter({ hasText: longDisplayName });
    await expect(leader.locator('.board-breakdown')).toContainText(`${board.name} 170.0`);
    await expect(leader.locator('.board-breakdown')).toContainText(`${board.missing} Unranked`);
    await expect(leader.locator('.total')).toHaveText('170.0');
    await page.evaluate(() => document.fonts.ready);
    const widths = await page.evaluate(() => {
      const table = document.querySelector('table.global-rankings');
      return {
        document: document.documentElement.scrollWidth,
        table: table?.scrollWidth ?? 0,
        client: table?.clientWidth ?? 0,
      };
    });
    expect(widths.document).toBeLessThanOrEqual(375);
    expect(widths.table, JSON.stringify(widths)).toBeLessThanOrEqual(widths.client);
    await expect(page.locator('table.global-rankings tbody tr')).toHaveCount(50);
    expect(await page.locator('.pager a').count()).toBeGreaterThan(0);
    await expect(page.locator('table.global-rankings a.name', { hasText: longDisplayName })).toBeVisible();
    await expect(page.locator(`table.global-rankings a.name[href*="${longLogin}"]`)).toBeVisible();
    for (const cell of await page.locator('table.global-rankings tbody td').all()) {
      expect(parseFloat(await cell.evaluate((element) => getComputedStyle(element).fontSize))).toBeGreaterThanOrEqual(16);
    }
    for (const link of await page.locator('table.global-rankings a.name, .pager a').all()) {
      expect((await link.boundingBox())?.height).toBeGreaterThanOrEqual(44);
    }
    await capture(page, 'rankings-mobile');
    let found = 0;
    for (;;) {
      found += await page.locator(`table.global-rankings a.name[href*="${prefix}"]`).count();
      found += await page.locator(`table.global-rankings a.name[href*="${longLogin}"]`).count();
      const next = page.getByRole('link', { name: 'Next ›', exact: true });
      if (await next.count() === 0) break;
      await next.click();
    }
    expect(found).toBe(55);
  } finally {
    await query('DELETE FROM users WHERE username LIKE $1 OR username = $2', [`${prefix}%`, longLogin]);
  }
});

test('rankings player cell shows the owner country flag', async ({ page }) => {
  const stamp = `${Date.now()}_${Math.floor(Math.random() * 10000)}`;
  const [owner] = await query<{ user_id: string }>(
    `INSERT INTO users (username, display_name, country)
     VALUES ($1, 'Ranking Flag GB', 'GB') RETURNING user_id`,
    [`ranking-flag-gb-${stamp}`],
  );
  try {
    const board = await emptyBoard();
    const [snake] = await query<{ battlesnake_id: string }>(
      `INSERT INTO battlesnakes (user_id, name, url, visibility)
       VALUES ($1, $2, 'https://example.com', 'private') RETURNING battlesnake_id`,
      [owner.user_id, `Ranking Flag Snake ${stamp}`],
    );
    await query(
      `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
       VALUES ($1, $3, $2, 10, 15, 0, 15)`,
      [board.leaderboard_id, snake.battlesnake_id, board.season_id],
    );
    await registerFixtureEntries();

    const row = await findRankingRow(page, `/users/ranking-flag-gb-${stamp}/${owner.user_id}`);
    await expect(row.getByRole('link', { name: 'Ranking Flag GB' })).toBeVisible();
    await expect(row.locator('img.flag')).toHaveAttribute('alt', 'United Kingdom flag');
  } finally {
    await query('DELETE FROM users WHERE user_id = $1', [owner.user_id]);
  }
});

test('guide wraps the leader and separates skewed curve labels at 375px', async ({ page }) => {
  const prefix = `curve-${Date.now()}-`;
  const name = 'W'.repeat(100);
  const board = await emptyBoard();
  try {
    await query(
      `WITH owners AS (
         INSERT INTO users (username, display_name)
         SELECT $1::text || n, CASE WHEN n=10 THEN $2::text END
         FROM generate_series(0,10) n RETURNING user_id, username
       ), snakes AS (
         INSERT INTO battlesnakes (user_id, name, url, visibility)
         SELECT user_id, username, 'https://example.com', 'private' FROM owners
         RETURNING battlesnake_id, name
       )
       INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id, games_played, display_score, public_sigma, public_mu)
       SELECT $3, $4, battlesnake_id, 10, 0, 0,
              CASE WHEN name=$1 || '10' THEN 1000 ELSE right(name,1)::int END FROM snakes`,
      [prefix, name, board.leaderboard_id, board.season_id],
    );
    await registerFixtureEntries();
    await checkOwners(board.leaderboard_id, 11);
    await page.setViewportSize({ width: 375, height: 812 });
    await page.goto('/leaderboards/scoring');
    await page.evaluate(() => document.fonts.ready);
    const link = page.locator('.grade-leader a');
    await expect(link).toHaveText(name);
    const box = (await link.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(375);
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);

    const chart = page.locator('.grade-charts figure').filter({ hasText: board.name });
    const labels = chart.locator('text[text-anchor="middle"]');
    await expect(labels).toHaveText(['0.0', '0', '5.0', '50', '9.0', '90', '1000.0', '10000.0']);
    const overlaps = await labels.evaluateAll(nodes => {
      const boxes = nodes.map(node => node.getBoundingClientRect());
      return boxes.some((a, i) => boxes.slice(i + 1).some(b =>
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom));
    });
    expect(overlaps).toBe(false);
  } finally {
    await query('DELETE FROM users WHERE username LIKE $1', [prefix + '%']);
  }
});

test('guide wraps a long season name at 375px', async ({ page }) => {
  // Exactly MAX_SEASON_NAME_CHARS unbroken characters, so the schedule
  // paragraph only fits at 375px if the scoped overflow-wrap rule works.
  const name = 'W'.repeat(100);
  const actives = await query<{ season_id: string; name: string }>(
    `SELECT s.season_id, s.name
     FROM leaderboard_seasons s JOIN leaderboards l USING (leaderboard_id)
     WHERE l.disabled_at IS NULL AND l.visibility = 'public'
       AND s.starts_at <= now() AND (s.ends_at IS NULL OR now() < s.ends_at)`,
  );
  try {
    await query(
      `UPDATE leaderboard_seasons SET name = $1 WHERE season_id = ANY($2::uuid[])`,
      [name, actives.map((season) => season.season_id)],
    );
    await page.setViewportSize({ width: 375, height: 812 });
    await page.goto('/leaderboards/scoring');
    await page.evaluate(() => document.fonts.ready);
    await expect(page.locator('section#seasons p', { hasText: name })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
  } finally {
    // The fixture must not leak onto other pages or other specs.
    for (const season of actives) {
      await query('UPDATE leaderboard_seasons SET name = $1 WHERE season_id = $2', [
        season.name,
        season.season_id,
      ]);
    }
  }
});

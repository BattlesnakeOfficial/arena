import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';
import type { Page } from '@playwright/test';

const ACHIEVEMENTS = '/customizations/achievements';
const NAMES = ['First Win', 'Crowd Pleaser', 'Constrictor Champ', 'Slow and Steady', 'Ladder Regular'];

test('guest ladder fits a phone and tabs navigate', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto(ACHIEVEMENTS);
  await page.evaluate(() => document.fonts.ready);
  await expect(page.getByRole('heading', { name: 'Achievements', level: 1 })).toBeVisible();
  const ladder = page.locator('ol.cz-ladder');
  const steps = ladder.locator('li.cz-step');
  await expect(steps).toHaveCount(5);
  // The "Coming soon" (teaser from 2026-12-28T17:00Z) and "Moments"
  // (from 2027-01-08T17:00Z) heading counts that used to live here were
  // wall-clock-dependent on the PRODUCTION registry (DEV-2742) — the
  // pure pre/post-release and teaser-window assertions live in
  // server/src/routes/customizations.rs tests
  // (`season1_items_hidden_until_release_and_visible_after`,
  // `season1_teasers_render_countdowns_only`).
  for (let index = 0; index < NAMES.length; index++) {
    await expect(steps.nth(index).getByRole('heading', { name: NAMES[index] })).toBeVisible();
    await expect(steps.nth(index).locator('.cz-step-state')).toHaveText('Locked');
  }
  const tabs = page.getByRole('navigation', { name: 'Customizations' });
  await expect(tabs.getByRole('link', { name: 'Achievements' })).toHaveAttribute('aria-current', 'page');
  await expect(tabs.getByRole('link', { name: 'Catalog' })).not.toHaveAttribute('aria-current');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(true);
  for (const link of await tabs.getByRole('link').all()) {
    expect((await link.boundingBox())?.height).toBeGreaterThanOrEqual(44);
  }
  for (const selector of ['body', '.cz-step-description', '.cz-step-reward']) {
    expect(await page.locator(selector).first().evaluate(el => parseFloat(getComputedStyle(el).fontSize))).toBeGreaterThanOrEqual(16);
  }
  for (const selector of ['.cz-ladder', '.cz-step-card', '.cz-step-reward']) {
    for (const element of await page.locator(selector).all()) {
      const dimensions = await element.evaluate(el => ({
        right: el.getBoundingClientRect().right,
        scrollWidth: el.scrollWidth,
        clientWidth: el.clientWidth,
      }));
      expect(dimensions.right).toBeLessThanOrEqual(375);
      expect(dimensions.scrollWidth).toBeLessThanOrEqual(dimensions.clientWidth);
    }
  }
  const footer = page.locator('.cz-ladder-foot');
  await expect(footer.getByRole('link', { name: 'Browse the full catalog' })).toBeVisible();
  const footerText = await footer.locator('p').boundingBox();
  const catalogLink = await footer.getByRole('link').boundingBox();
  expect(catalogLink!.y).toBeGreaterThanOrEqual(footerText!.y + footerText!.height);
  await tabs.getByRole('link', { name: 'Catalog' }).click();
  await expect(page).toHaveURL(/\/customizations$/);
  await expect(page.getByRole('navigation', { name: 'Customizations' }).getByRole('link', { name: 'Catalog' })).toHaveAttribute('aria-current', 'page');
  await page.getByRole('link', { name: 'See the achievement ladder' }).click();
  await expect(page).toHaveURL(new RegExp(`${ACHIEVEMENTS}$`));
  await expect(page.locator('.links a[href="/customizations"]')).toHaveClass(/active/);
});

test('desktop ladder has a connector rail', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto(ACHIEVEMENTS);
  await expect(page.getByRole('heading', { name: 'Achievements', level: 1 })).toBeVisible();
  const rail = await page.locator('.cz-step').first().evaluate(el => {
    const style = getComputedStyle(el, '::before');
    return { border: parseFloat(style.borderLeftWidth), height: parseFloat(style.height) };
  });
  expect(rail.border).toBeGreaterThan(0);
  expect(rail.height).toBeGreaterThan(0);
});

test('signed-in Frog reward unlocks only the first step', async ({ authenticatedPage, mockUser }) => {
  const [user] = await query<{ user_id: string }>('SELECT user_id FROM users WHERE username = $1', [mockUser.login]);
  await query("INSERT INTO customization_grants (user_id, customization_type, slug, source) VALUES ($1, 'head', 'frog', 'achievement')", [user.user_id]);
  await authenticatedPage.goto(ACHIEVEMENTS);
  const steps = authenticatedPage.locator('ol.cz-ladder li.cz-step');
  await expect(steps.first().locator('.cz-step-state')).toHaveText('Unlocked');
  await expect(steps.nth(1).locator('.cz-step-state')).toHaveText('Locked');
  await expect(steps.nth(1).locator('.cz-next-up')).toHaveText('Next up');
  await expect(steps.locator('.cz-next-up')).toHaveCount(1);
});

// DEV-2877: Sets/Moments/More text-card grids ride .cz-grid but need wide
// columns. The e2e server runs the production registry at the real wall
// clock, so the real grids render only from 2027-01-01T17:00Z (Sets) and
// 2027-01-08T17:00Z (Moments — Giant Slayer); before those dates the only
// layout-true guard is to mount the real markup classes on the real page
// and measure them against the served stylesheet. Server-side rendering
// (content + no-leak) is covered by the achievements_page_response_* and
// season1_* tests in server/src/routes/customizations.rs.
const TEXT_CARD_GRIDS = ['cz-sets-grid', 'cz-moments-grid', 'cz-more-grid'];
const GRID_FIXTURE = 'dev2877';

type GridMeasure = { itemWidth: number; gridWidth: number; tracks: number };

// Mirrors achievements_body (customizations.rs:668–703):
// section.cz-ladder-section > div.cz-grid.<override> > div.cz-item.
// Track sizing is content-independent (auto-fill), so one .cz-item per
// grid measures the same columns the real cards will get.
async function mountGridFixtures(page: Page): Promise<void> {
  await page.evaluate(({ fixture, grids }) => {
    const host = document.querySelector('main .page')!;
    for (const gridClass of grids) {
      const section = document.createElement('section');
      section.className = 'cz-ladder-section';
      section.dataset.fixture = fixture;
      const grid = document.createElement('div');
      grid.className = `cz-grid ${gridClass}`;
      grid.innerHTML = `
        <div class="cz-item">
          <div class="cz-step-heading"><h3>Starter Ladder</h3></div>
          <p class="cz-step-description">Finish the three starter challenges.</p>
        </div>`;
      section.appendChild(grid);
      host.appendChild(section);
    }
  }, { fixture: GRID_FIXTURE, grids: TEXT_CARD_GRIDS });
}

async function measureGrid(page: Page, gridClass: string): Promise<GridMeasure> {
  return page.evaluate(({ fixture, gridClass }) => {
    const grid = document.querySelector(`[data-fixture="${fixture}"] .cz-grid.${gridClass}`)!;
    const item = grid.querySelector('.cz-item')!;
    return {
      itemWidth: item.getBoundingClientRect().width,
      gridWidth: grid.clientWidth,
      // auto-fill keeps its empty tracks in the used value, so this counts
      // the real column count even with a single card.
      tracks: getComputedStyle(grid).gridTemplateColumns.trim().split(/\s+/).length,
    };
  }, { fixture: GRID_FIXTURE, gridClass });
}

test('text-card achievement grids are wide at 1280 and single-column at 375', async ({ page }) => {
  // Desktop: the 860px .cz-ladder-section fits two ~423px columns.
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto(ACHIEVEMENTS);
  await page.evaluate(() => document.fonts.ready);
  await mountGridFixtures(page);
  for (const gridClass of TEXT_CARD_GRIDS) {
    const { itemWidth, tracks } = await measureGrid(page, gridClass);
    expect(itemWidth, `${gridClass} card width at 1280w`).toBeGreaterThanOrEqual(280);
    expect(tracks, `${gridClass} column count at 1280w`).toBe(2);
  }

  // Phone: exactly one column filling the content width, and the page
  // (real content + fixtures) must not scroll horizontally.
  await page.setViewportSize({ width: 375, height: 812 });
  for (const gridClass of TEXT_CARD_GRIDS) {
    const { itemWidth, gridWidth, tracks } = await measureGrid(page, gridClass);
    expect(tracks, `${gridClass} column count at 375w`).toBe(1);
    expect(itemWidth, `${gridClass} card fills the content width at 375w`).toBeGreaterThanOrEqual(gridWidth - 1);
  }
  expect(
    await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth),
  ).toBe(true);
});

test('catalog swatch grids keep swatch-width columns', async ({ page }) => {
  // .cz-grid is shared with the catalog swatch tiles; DEV-2877 must not
  // broaden it. At 1280w the ~1136px content area resolves 8 tracks of
  // ~130px; the 320px text-card template would resolve 3.
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto('/customizations');
  const grids = page.locator('main .cz-grid');
  await expect(grids.first()).toBeVisible();
  for (const grid of await grids.all()) {
    const tracks = await grid.evaluate(
      (el) => getComputedStyle(el).gridTemplateColumns.trim().split(/\s+/).length,
    );
    expect(tracks).toBeGreaterThanOrEqual(4);
  }
});

// 1,240 finished ladder games, 310 of them outright wins, each against a
// rival. finished_at is old so the recent-game reconciler ignores them, and
// the snakes are private so they stay out of other specs' game builder.
async function seedLadderProgress(userId: string, rivalName: string) {
  const [rival] = await query<{ user_id: string }>(
    'INSERT INTO users (username) VALUES ($1) RETURNING user_id', [rivalName],
  );
  const snake = async (owner: string, name: string) => {
    const [row] = await query<{ battlesnake_id: string }>(
      `INSERT INTO battlesnakes (user_id, name, url, visibility)
       VALUES ($1, $2, 'https://example.com/progress', 'private') RETURNING battlesnake_id`,
      [owner, name],
    );
    return row.battlesnake_id;
  };
  const owned = await snake(userId, 'Progress snake');
  const opponent = await snake(rival.user_id, 'Progress rival');
  const [entry] = await query<{ leaderboard_entry_id: string }>(
    `INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
     SELECT s.leaderboard_id, s.season_id, $1
     FROM leaderboard_seasons s JOIN leaderboards l USING (leaderboard_id)
     WHERE l.name = 'Standard 11x11' AND s.starts_at <= NOW() AND (s.ends_at IS NULL OR s.ends_at > NOW())
     RETURNING leaderboard_entry_id`,
    [owned],
  );
  await query(
    `WITH seeded AS (
       INSERT INTO games (board_size, game_type, status, created_at, finished_at)
       SELECT '11x11', 'Standard', 'finished', NOW() - INTERVAL '30 days', NOW() - INTERVAL '30 days'
       FROM generate_series(1, 1240) RETURNING game_id
     ), numbered AS (
       SELECT game_id, row_number() OVER () <= 310 AS won FROM seeded
     )
     INSERT INTO game_battlesnakes (game_id, battlesnake_id, leaderboard_entry_id, placement)
     SELECT game_id, $1::uuid, $2::uuid, CASE WHEN won THEN 1 ELSE 2 END FROM numbered
     UNION ALL
     SELECT game_id, $3::uuid, NULL::uuid, CASE WHEN won THEN 2 ELSE 1 END FROM numbered`,
    [owned, entry.leaderboard_entry_id, opponent],
  );
}

// Finds everything by owner, so it also cleans up after a seed that stopped
// halfway. Children go before parents.
async function deleteLadderProgress(usernames: string[], rivalName: string) {
  const snakes = `SELECT battlesnake_id FROM battlesnakes JOIN users USING (user_id) WHERE username = ANY($1::text[])`;
  const games = await query<{ game_id: string }>(
    `SELECT DISTINCT game_id FROM game_battlesnakes WHERE battlesnake_id IN (${snakes})`, [usernames],
  );
  const gameIds = games.map(({ game_id }) => game_id);
  await query('DELETE FROM game_battlesnakes WHERE game_id = ANY($1::uuid[])', [gameIds]);
  await query('DELETE FROM games WHERE game_id = ANY($1::uuid[])', [gameIds]);
  await query(`DELETE FROM leaderboard_entries WHERE battlesnake_id IN (${snakes})`, [usernames]);
  await query(`DELETE FROM battlesnakes WHERE battlesnake_id IN (${snakes})`, [usernames]);
  await query('DELETE FROM users WHERE username = $1', [rivalName]);
}

test('locked count achievements show progress that fits a phone', async ({ authenticatedPage: page, mockUser }, testInfo) => {
  const rivalName = `rival_${mockUser.login}`;
  const [user] = await query<{ user_id: string }>('SELECT user_id FROM users WHERE username = $1', [mockUser.login]);
  const cards = [
    { index: 3, text: '1,240 / 3,000 ladder games', unit: 'ladder games', value: 1240, max: 3000 },
    { index: 4, text: '310 / 1,000 ladder wins', unit: 'ladder wins', value: 310, max: 1000 },
  ];
  const steps = page.locator('ol.cz-ladder li.cz-step');
  const expectProgress = async () => {
    for (const { index, text, unit, value, max } of cards) {
      const step = steps.nth(index);
      await expect(step.getByText(text, { exact: true })).toBeVisible();
      const bar = step.getByRole('progressbar', { name: unit });
      await expect(bar).toBeVisible();
      expect(await bar.evaluate((el: HTMLProgressElement) => ({ value: el.value, max: el.max }))).toEqual({ value, max });
    }
  };
  // Both cards in one image: clip from the top of the first to the bottom
  // of the second.
  const attachCards = async (name: string) => {
    const first = (await steps.nth(3).boundingBox())!;
    const last = (await steps.nth(4).boundingBox())!;
    const scrollY = await page.evaluate(() => window.scrollY);
    const path = testInfo.outputPath(`${name}.png`);
    await page.screenshot({
      path,
      fullPage: true,
      clip: { x: 0, y: first.y + scrollY, width: 375, height: last.y + last.height - first.y },
    });
    await testInfo.attach(name, { path, contentType: 'image/png' });
  };

  try {
    await seedLadderProgress(user.user_id, rivalName);
    await page.setViewportSize({ width: 375, height: 812 });
    await page.emulateMedia({ colorScheme: 'light' });
    await page.goto(ACHIEVEMENTS);
    await page.evaluate(() => document.fonts.ready);
    await expectProgress();
    await expect(page.locator('.count-progress')).toHaveCount(2);

    expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(true);
    for (const { index } of cards) {
      const card = steps.nth(index).locator('.cz-step-card');
      const cardBox = (await card.boundingBox())!;
      expect(cardBox.x + cardBox.width).toBeLessThanOrEqual(375);
      for (const element of [card, card.locator('.count-progress'), card.locator('.count-progress-bar')]) {
        const box = (await element.boundingBox())!;
        expect(box.width).toBeGreaterThan(0);
        expect(box.x).toBeGreaterThanOrEqual(cardBox.x);
        expect(box.x + box.width).toBeLessThanOrEqual(cardBox.x + cardBox.width);
        expect(await element.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
      }
    }
    await attachCards('achievement-progress-375-light');

    await page.emulateMedia({ colorScheme: 'dark' });
    await page.goto(ACHIEVEMENTS);
    await page.evaluate(() => document.fonts.ready);
    await expect(page.locator('html')).toHaveAttribute('data-app-theme', 'dark');
    await expectProgress();
    await attachCards('achievement-progress-375-dark');
  } finally {
    await page.emulateMedia({ colorScheme: 'light' });
    await deleteLadderProgress([mockUser.login, rivalName], rivalName);
  }
});

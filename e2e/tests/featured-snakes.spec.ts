import type { Locator, Page } from '@playwright/test';
import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

/** Near-black, orange, near-white and gray, all wearing public art. */
const SNAKES = [
  { name: 'Showcase Delta', color: '#050505', head: 'bendr', tail: 'bolt', score: 71.4, games: 1204 },
  { name: 'Showcase Charlie', color: '#ff8800', head: 'smile', tail: 'curled', score: 52.8, games: 318 },
  { name: 'Showcase Alpha', color: '#fafafa', head: 'pixel', tail: 'pixel', score: 64.2, games: 907 },
  { name: 'Showcase Bravo', color: '#888888', head: 'evil', tail: 'sharp', score: 48.1, games: 56 },
];

const PHONE = { width: 375, height: 812 };
const DESKTOP = { width: 1280, height: 900 };

/** The computed styles that must not depend on the snake's own color. */
async function cardStyles(card: Locator) {
  return card.evaluate((el) => {
    const color = (selector: string) => {
      const found = el.querySelector(selector);
      if (!found) throw new Error(`card has no ${selector}`);
      return getComputedStyle(found).color;
    };
    const scard = el.matches('.scard') ? el : el.querySelector('.scard');
    if (!scard) throw new Error('no .scard');
    return {
      name: color('.name'),
      dt: color('dt'),
      dd: color('dd'),
      background: getComputedStyle(scard).backgroundColor,
    };
  });
}

/** Fails if the page, or any one card, is wider than its box. */
async function expectNoSidewaysOverflow(page: Page, cards: Locator) {
  const widths = await cards.evaluateAll((els) => [
    [document.documentElement.scrollWidth, document.documentElement.clientWidth],
    ...els.map((el) => [el.scrollWidth, el.clientWidth]),
  ]);
  expect(widths.length).toBeGreaterThan(1);
  for (const [scroll, client] of widths) expect(scroll).toBeLessThanOrEqual(client);
}

async function box(locator: Locator) {
  const found = await locator.boundingBox();
  if (!found) throw new Error('element has no box');
  return found;
}

/** Every ladder name and score sits, visibly, inside its own card. */
async function expectLaddersInsideCards(cards: Locator) {
  for (const card of await cards.all()) {
    await expect(card.locator('dt')).toHaveCount(2);
    await expect(card.locator('dd')).toHaveCount(2);
    const outer = await box(card);
    for (const part of await card.locator('dt a, dd').all()) {
      const inner = await box(part);
      expect(inner.width).toBeGreaterThan(0);
      expect(inner.height).toBeGreaterThan(0);
      expect(inner.x).toBeGreaterThanOrEqual(outer.x);
      expect(inner.y).toBeGreaterThanOrEqual(outer.y);
      expect(inner.x + inner.width).toBeLessThanOrEqual(outer.x + outer.width);
      expect(inner.y + inner.height).toBeLessThanOrEqual(outer.y + outer.height);
    }
  }
}

test('an owner features up to three snakes on their profile', async ({
  authenticatedPage: page,
  mockUser,
}, testInfo) => {
  // Screenshots ride along in the Playwright report as review evidence.
  const capture = async (shot: string) => {
    const path = testInfo.outputPath(`${shot}.png`);
    await page.mouse.move(0, 0);
    await page.screenshot({ path, fullPage: true, animations: 'disabled' });
    await testInfo.attach(shot, { path, contentType: 'image/png' });
  };
  const stamp = `${testInfo.workerIndex}${Date.now()}`;
  const shortLadder = `Showcase Ladder ${stamp}`;
  // The longest name a private ladder allows, with nowhere to break.
  const longLadder = `Unbroken${stamp}`.padEnd(100, 'x');
  const ladderIds: string[] = [];
  const snakeIds = new Map<string, string>();

  try {
    const [user] = await query<{ user_id: string }>(
      'SELECT user_id FROM users WHERE username = $1',
      [mockUser.login],
    );
    for (const snake of SNAKES) {
      const [row] = await query<{ battlesnake_id: string }>(
        `INSERT INTO battlesnakes (user_id, name, url, visibility, color, head, tail)
         VALUES ($1, $2, 'https://example.com/showcase', 'private', $3, $4, $5)
         RETURNING battlesnake_id`,
        [user.user_id, snake.name, snake.color, snake.head, snake.tail],
      );
      snakeIds.set(snake.name, row.battlesnake_id);
    }
    const profile = `/users/${mockUser.login}/${user.user_id}`;
    const cards = page.locator('.featured-card');
    const lowerCards = page.locator('.snakes .scard');
    const row = (name: string) =>
      page.locator('table.my-snakes tbody tr', {
        has: page.getByRole('link', { name, exact: true }),
      });
    const toggle = async (name: string, action: 'Feature' | 'Unfeature') => {
      await page.goto('/battlesnakes');
      await row(name).getByRole('button', { name: action, exact: true }).click();
      await expect(page).toHaveURL('/battlesnakes');
    };
    const badge = (name: string) =>
      row(name).locator('.badge').getByText('Featured', { exact: true });

    // Nothing picked yet: the owner is invited to choose.
    await page.setViewportSize(PHONE);
    await page.goto(profile);
    const nudge = page.locator('.featured-nudge');
    await expect(nudge.getByText('Show off your favorites')).toBeVisible();
    const choose = nudge.getByRole('link', { name: 'Choose snakes', exact: true });
    expect((await box(choose)).height).toBeGreaterThanOrEqual(44);
    await capture('featured-owner-nudge-375');
    await choose.click();
    await expect(page).toHaveURL('/battlesnakes');

    // Disabled ladders keep the matchmaker away from these fake snakes.
    for (const name of [shortLadder, longLadder]) {
      const [ladder] = await query<{ leaderboard_id: string }>(
        `INSERT INTO leaderboards (name, visibility, invite_code, disabled_at)
         VALUES ($1, 'private', $2, NOW()) RETURNING leaderboard_id`,
        [name, `featured-${ladderIds.length}-${stamp}`],
      );
      ladderIds.push(ladder.leaderboard_id);
      for (const snake of SNAKES) {
        const long = name === longLadder;
        if (long && snake.name === 'Showcase Charlie') continue;
        const snakeId = snakeIds.get(snake.name);
        await query(
          `INSERT INTO leaderboard_entries
             (leaderboard_id, season_id, battlesnake_id, games_played, public_mu, public_sigma)
           VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2, $3, $4, 0)`,
          [ladder.leaderboard_id, snakeId, snake.games, long ? snake.score - 30 : snake.score],
        );
        await query(
          `INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id, disabled_at)
           VALUES ($1, $2, CASE WHEN $3 THEN NOW() END)`,
          [ladder.leaderboard_id, snakeId, long && snake.name === 'Showcase Delta'],
        );
      }
    }

    for (const name of ['Showcase Delta', 'Showcase Charlie', 'Showcase Alpha']) {
      await toggle(name, 'Feature');
      await expect(page.getByText('Featured on your profile.')).toBeVisible();
      await expect(badge(name)).toBeVisible();
    }
    await toggle('Showcase Bravo', 'Feature');
    await expect(
      page.getByText('You already feature 3 snakes. Unfeature one first.'),
    ).toBeVisible();
    await expect(badge('Showcase Bravo')).toHaveCount(0);

    await toggle('Showcase Charlie', 'Unfeature');
    await expect(page.getByText('No longer featured on your profile.')).toBeVisible();
    await expect(badge('Showcase Charlie')).toHaveCount(0);
    await toggle('Showcase Bravo', 'Feature');
    await expect(badge('Showcase Bravo')).toBeVisible();
    const buttons = await page.locator('.featured-toggle').all();
    expect(buttons).toHaveLength(4);
    for (const button of buttons) {
      expect((await box(button)).height).toBeGreaterThanOrEqual(44);
    }
    await page.goto('/battlesnakes'); // without the flash
    await capture('featured-your-battlesnakes-375');
    await expectNoSidewaysOverflow(page, page.locator('table.my-snakes .row-actions'));

    // Three stacked cards on a phone, in the order they were added.
    await page.emulateMedia({ colorScheme: 'light' });
    await page.goto(profile);
    await expect(nudge).toHaveCount(0);
    await expect(cards.locator('.name a')).toHaveText([
      'Showcase Delta',
      'Showcase Alpha',
      'Showcase Bravo',
    ]);
    await expect(lowerCards.locator('.name a')).toHaveText(['Showcase Charlie']);
    const stacked = await Promise.all((await cards.all()).map(box));
    expect(stacked[1].y).toBeGreaterThanOrEqual(stacked[0].y + stacked[0].height);
    expect(stacked[2].y).toBeGreaterThanOrEqual(stacked[1].y + stacked[1].height);
    await expectNoSidewaysOverflow(page, cards);
    await expectLaddersInsideCards(cards);
    const pausedRow = cards.first().locator('.meta-list > div', { hasText: longLadder });
    await expect(pausedRow.locator('dt a')).toHaveText(longLadder);
    await expect(pausedRow.locator('dd')).toHaveText('41.4 · 1204 games · paused');
    await capture('featured-profile-three-375');

    // Side by side and equal from 900px, where the columns are narrowest.
    for (const size of [{ width: 900, height: 900 }, DESKTOP]) {
      await page.setViewportSize(size);
      await expectNoSidewaysOverflow(page, cards);
      await expectLaddersInsideCards(cards);
      const [first, ...rest] = await Promise.all((await cards.all()).map(box));
      expect(rest).toHaveLength(2);
      for (const other of rest) {
        expect(Math.abs(other.y - first.y)).toBeLessThan(1);
        expect(Math.abs(other.width - first.width)).toBeLessThan(1);
        expect(Math.abs(other.height - first.height)).toBeLessThan(1);
        expect(other.x).toBeGreaterThan(first.x);
      }
    }

    // Text never takes the snake's color, and the art keeps its outline, for
    // near-black, near-white and gray snakes in both themes.
    for (const theme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: theme });
      await page.setViewportSize(DESKTOP);
      await page.goto(profile);
      await expect(page.locator(`html[data-app-theme="${theme}"]`)).toHaveCount(1);
      await expect(cards).toHaveCount(3);
      const listed = await cardStyles(lowerCards.first());
      for (const card of await cards.all()) {
        expect(await cardStyles(card)).toEqual(listed);
        const filter = await card
          .locator('.snake-avatar')
          .evaluate((el) => getComputedStyle(el).filter);
        expect(filter).toContain('drop-shadow');
      }
      await capture(`featured-profile-three-1280-${theme}`);
    }
    await page.setViewportSize(PHONE);
    await capture('featured-profile-three-375-dark');
    await page.emulateMedia({ colorScheme: 'light' });
    await page.setViewportSize(DESKTOP);

    // Hover moves the card and its snake, unless the visitor asked for less motion.
    const transforms = () =>
      cards.first().evaluate((el) => {
        const art = el.querySelector('.snake-avatar');
        if (!art) throw new Error('card has no art');
        return [getComputedStyle(el).transform, getComputedStyle(art).transform];
      });
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await cards.first().hover();
    expect(await cards.first().evaluate((el) => el.matches(':hover'))).toBe(true);
    expect(await transforms()).toEqual(['none', 'none']);
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await cards.first().hover();
    await expect.poll(async () => (await transforms()).includes('none')).toBe(false);

    // The social card draws the same three.
    const social = await page.request.get(`/og/users/${user.user_id}.png`);
    expect(social.status()).toBe(200);
    await testInfo.attach('featured-social-card', {
      body: await social.body(),
      contentType: 'image/png',
    });

    // A single pick gets the hero: art beside the details, above them on a phone.
    // The long ladder goes first: the lower list, unlike the cards, doesn't wrap it.
    await query('DELETE FROM leaderboards WHERE leaderboard_id = $1', [ladderIds[1]]);
    await toggle('Showcase Alpha', 'Unfeature');
    await toggle('Showcase Bravo', 'Unfeature');
    await page.goto(profile);
    await expect(cards.locator('.name a')).toHaveText(['Showcase Delta']);
    const art = page.locator('.featured-solo .featured-art');
    const details = page.locator('.featured-solo .scard');
    let [artBox, detailsBox] = [await box(art), await box(details)];
    expect(artBox.x + artBox.width).toBeLessThanOrEqual(detailsBox.x + 1);
    expect(Math.abs(artBox.y - detailsBox.y)).toBeLessThan(1);
    await capture('featured-profile-one-1280');
    await page.setViewportSize(PHONE);
    [artBox, detailsBox] = [await box(art), await box(details)];
    expect(artBox.y + artBox.height).toBeLessThanOrEqual(detailsBox.y + 1);
    await expectNoSidewaysOverflow(page, cards);
    await capture('featured-profile-one-375');
  } finally {
    // Deleting a ladder cascades to its season, entries and registrations.
    await query('DELETE FROM leaderboards WHERE leaderboard_id = ANY($1)', [ladderIds]);
    await query('DELETE FROM battlesnakes WHERE battlesnake_id = ANY($1)', [
      [...snakeIds.values()],
    ]);
  }
});

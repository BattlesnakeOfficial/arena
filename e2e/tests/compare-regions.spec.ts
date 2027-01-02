import http from 'node:http';
import { AddressInfo } from 'node:net';
import type { Page, TestInfo } from '@playwright/test';
import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

// DEV-3693: Compare regions sends one board to a snake from every engine
// region, and the owner can switch to the best one.

const WEST = 'US-West (Oregon)';
const EAST = 'US-East (Virginia)';
const EUROPE = 'Europe (Frankfurt)';
const REGIONS = ['us-west1', 'us-east4', 'europe-west4'] as const;
const PHONE = { width: 390, height: 844 };
const DESKTOP = { width: 1280, height: 900 };

// Every snake this file makes. They are private and deleted again: all specs
// share one database.
const snakeIds: string[] = [];

test.afterEach(async () => {
  await query('DELETE FROM battlesnakes WHERE battlesnake_id = ANY($1)', [snakeIds.splice(0)]);
});

async function seedSnake(login: string, name: string, url: string): Promise<string> {
  const [snake] = await query<{ battlesnake_id: string }>(
    `INSERT INTO battlesnakes (user_id, name, url, visibility)
     SELECT user_id, $2, $3, 'private' FROM users WHERE username = $1
     RETURNING battlesnake_id`,
    [login, name, url]
  );
  snakeIds.push(snake.battlesnake_id);
  return snake.battlesnake_id;
}

/** A region's counted moves in ms, or the reason its warm-ups failed. */
type Seed = number[] | string;

/** A finished comparison, with the regions in the order of `REGIONS`. */
async function seedRun(snakeId: string, seeds: [Seed, Seed, Seed]) {
  await query('DELETE FROM snake_region_runs WHERE battlesnake_id = $1', [snakeId]);
  const [run] = await query<{ run_id: string }>(
    `INSERT INTO snake_region_runs
       (run_id, battlesnake_id, status, tested_url, tested_region, started_at, finished_at)
     SELECT gen_random_uuid(), battlesnake_id, 'finished', url, engine_region, now(), now()
     FROM battlesnakes WHERE battlesnake_id = $1 RETURNING run_id`,
    [snakeId]
  );
  let seq = 0;
  for (const [i, seed] of seeds.entries()) {
    const calls =
      typeof seed === 'string'
        ? [0, 1].map(() => ({ step: 'warmup', status: 'snake_failure', ms: null, summary: seed }))
        : [480, ...seed].map((ms, n) => ({
            step: n === 0 ? 'warmup' : 'move',
            status: 'healthy',
            ms,
            summary: 'ok',
          }));
    for (const call of calls) {
      await query(
        `INSERT INTO snake_region_run_calls
           (run_id, seq, region, step, status, latency_ms, summary)
         VALUES ($1, $2, $3, $4, $5, $6, $7)`,
        [run.run_id, seq++, REGIONS[i], call.step, call.status, call.ms, call.summary]
      );
    }
  }
}

/** Screenshots ride along in the Playwright report as review evidence. */
async function capture(page: Page, testInfo: TestInfo, shot: string) {
  const path = testInfo.outputPath(`${shot}.png`);
  await page.mouse.move(0, 0);
  await page.screenshot({ path, fullPage: true, animations: 'disabled' });
  await testInfo.attach(shot, { path, contentType: 'image/png' });
}

const row = (page: Page, region: string) =>
  page.locator('table.region-results tbody tr', { hasText: region });

test.describe('Compare regions', () => {
  test('fills in while it runs, without a proxy', async ({ authenticatedPage: page, mockUser }) => {
    test.setTimeout(120_000);
    const server = http.createServer((req, res) => {
      req.resume();
      req.on('end', () => {
        setTimeout(() => {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(req.url === '/move' ? '{"move":"up"}' : '{}');
        }, 400);
      });
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));

    try {
      const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      const snakeId = await seedSnake(mockUser.login, 'Atlas Slither', url);
      await page.goto(`/battlesnakes/${snakeId}/profile`);
      await page.getByRole('button', { name: 'Compare regions', exact: true }).click();
      await expect(page).toHaveURL(`/battlesnakes/${snakeId}/regions`);
      await expect(page.getByText('Comparison in progress.')).toBeVisible();

      // The page refreshes itself until the run is over.
      await expect(page.getByText('Atlas Slither is already in a good region.')).toBeVisible({
        timeout: 60_000,
      });
      await expect(page.locator('[data-live-page-refresh]')).toHaveCount(0);
      // This server has no proxy token, so only US-West can be measured.
      await expect(row(page, WEST)).toContainText('5 of 5');
      for (const region of [EAST, EUROPE]) {
        await expect(row(page, region)).toContainText("Couldn't measure this region right now");
        await expect(row(page, region)).not.toContainText(' ms');
      }
    } finally {
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    }
  });

  test('recommends a switch, and the owner makes it', async ({
    authenticatedPage: page,
    mockUser,
  }, testInfo) => {
    const snakeId = await seedSnake(mockUser.login, 'Atlas Slither', 'https://snake.example');
    await seedRun(snakeId, [
      [96, 94, 97, 101, 95],
      [31, 28, 30, 44, 29],
      [118, 121, 117, 119, 164],
    ]);

    for (const [shot, size] of [
      ['compare-regions-desktop', DESKTOP],
      ['compare-regions-phone', PHONE],
    ] as const) {
      await page.setViewportSize(size);
      await page.goto(`/battlesnakes/${snakeId}/regions`);
      await expect(
        page.getByText(
          `${EAST} is the best region for Atlas Slither: about 30 ms per move, against 96 ms in ${WEST}, where it plays now.`
        )
      ).toBeVisible();
      await capture(page, testInfo, shot);
    }

    await page.getByRole('button', { name: `Switch to ${EAST}`, exact: true }).click();
    await expect(page).toHaveURL(`/battlesnakes/${snakeId}/profile`);
    await expect(
      page.getByText(
        `New games now call Atlas Slither from ${EAST}. Games already running stay where they started.`
      )
    ).toBeVisible();
    await expect(page.locator('.snake-meta .badge', { hasText: EAST })).toBeVisible();
  });

  test('fits a phone in every state', async ({ authenticatedPage: page, mockUser }, testInfo) => {
    const snakeId = await seedSnake(mockUser.login, 'Atlas Slither', 'https://snake.example');
    await page.setViewportSize(PHONE);
    const expectFits = async () => {
      const width = await page.evaluate(() => document.documentElement.scrollWidth);
      expect(width).toBeLessThanOrEqual(PHONE.width);
    };

    await page.goto(`/battlesnakes/${snakeId}/regions`);
    await expect(page.getByText('to find the region where it answers fastest.')).toBeVisible();
    await expectFits();

    // The longest texts: slow times, both badges and an unbroken reason.
    await seedRun(snakeId, [
      [4888, 4999, 4777],
      [4888, 4999, 4777, 4888, 4999],
      `Request failed: ${'x'.repeat(200)}`,
    ]);
    for (const scheme of ['light', 'dark'] as const) {
      await page.emulateMedia({ colorScheme: scheme });
      await page.goto(`/battlesnakes/${snakeId}/regions`);
      await expect(row(page, WEST)).toContainText('Not fully measured');
      await expect(row(page, EUROPE)).toContainText('Failed: Request failed');
      await expectFits();
      await capture(page, testInfo, `compare-regions-long-${scheme}`);
    }
  });
});

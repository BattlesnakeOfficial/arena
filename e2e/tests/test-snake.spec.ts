import http from 'node:http';
import { AddressInfo } from 'node:net';
import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

// DEV-3304: Test Snake calls the snake one call at a time from a background
// job, and the results page fills in as units finish.

interface FakeSnake {
  url: string;
  maxInFlight: () => number;
  moveCalls: () => number;
  close: () => Promise<void>;
}

// Replies after `delayMs` (the second /start takes 3.5s in total, below the
// 5s call timeout, so the run is observably mid-flight), tracking overlap.
async function startFakeSnake(delayMs: number): Promise<FakeSnake> {
  let inFlight = 0;
  let maxInFlight = 0;
  let moves = 0;
  let starts = 0;
  const server = http.createServer((req, res) => {
    inFlight += 1;
    maxInFlight = Math.max(maxInFlight, inFlight);
    const chunks: Buffer[] = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      let body: any = {};
      try {
        body = JSON.parse(Buffer.concat(chunks).toString() || '{}');
      } catch {
        body = {};
      }
      let wait = delayMs;
      if (req.method === 'POST' && req.url === '/start') {
        starts += 1;
        if (starts === 2) wait = 3500;
      }
      setTimeout(() => {
        let reply = '{}';
        if (req.method === 'GET') {
          reply = '{"apiversion":"1"}';
        } else if (req.url === '/move') {
          moves += 1;
          const x = body.you?.head?.x ?? 0;
          const y = body.you?.head?.y ?? 0;
          const cx = Math.floor((body.board?.width ?? 11) / 2);
          const cy = Math.floor((body.board?.height ?? 11) / 2);
          const move =
            Math.abs(cx - x) >= Math.abs(cy - y) ? (cx > x ? 'right' : 'left') : cy > y ? 'up' : 'down';
          reply = JSON.stringify({ move });
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(reply, () => {
          inFlight -= 1;
        });
      }, wait);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const port = (server.address() as AddressInfo).port;
  return {
    url: `http://127.0.0.1:${port}`,
    maxInFlight: () => maxInFlight,
    moveCalls: () => moves,
    close: () =>
      new Promise<void>((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}

test.describe('Test Snake runs', () => {
  test('runs sequentially with progressive results', async ({ authenticatedPage, mockUser }) => {
    test.setTimeout(120_000);
    const fake = await startFakeSnake(150);
    const [owner] = await query<{ user_id: string }>('SELECT user_id FROM users WHERE username = $1', [
      mockUser.login,
    ]);
    const [snake] = await query<{ battlesnake_id: string }>(
      `INSERT INTO battlesnakes (user_id, name, url, visibility)
       VALUES ($1, 'Sequential Snake', $2, 'public') RETURNING battlesnake_id`,
      [owner.user_id, fake.url]
    );
    const page = authenticatedPage;

    try {
      const started = await page.request.post(`/battlesnakes/${snake.battlesnake_id}/test`, {
        maxRedirects: 0,
      });
      expect(started.status()).toBe(303);
      const location = started.headers()['location'];
      expect(location).toMatch(new RegExp(`^/battlesnakes/${snake.battlesnake_id}/test/[0-9a-f-]{36}$`));

      await page.goto(location);
      await expect(page.getByRole('heading', { name: /Test Results/ })).toBeVisible();

      // The page refreshes itself; wait for a mid-run snapshot: identity and
      // the first game are in, a later game is still waiting.
      let snapshot = '';
      await expect
        .poll(
          async () => {
            try {
              const tables = await page.locator('table.test-results').count();
              const waiting = await page.getByText('Waiting for results…').count();
              if (tables >= 2 && waiting >= 1) {
                snapshot = await page.content();
                return true;
              }
            } catch {
              // The page was mid-reload; look again.
            }
            return false;
          },
          { timeout: 60_000, intervals: [250] }
        )
        .toBe(true);
      expect(snapshot).toContain('data-live-page-refresh');
      expect(snapshot).toContain('Test in progress');
      expect(snapshot).toContain('POST /start');

      await expect(page.locator('.alert-success')).toBeVisible({ timeout: 60_000 });
      await expect(page.locator('[data-live-page-refresh]')).toHaveCount(0);
      expect(fake.maxInFlight()).toBe(1);
      expect(fake.moveCalls()).toBeGreaterThan(0);
    } finally {
      await query('DELETE FROM battlesnakes WHERE battlesnake_id = $1', [snake.battlesnake_id]);
      await fake.close();
    }
  });

  test('non-owner gets 403 and logged-out gets 401 on both endpoints', async ({
    authenticatedPage,
    request,
  }) => {
    const username = `snake_owner_${Date.now()}`;
    const [other] = await query<{ user_id: string }>(
      'INSERT INTO users (username) VALUES ($1) RETURNING user_id',
      [username]
    );
    const [snake] = await query<{ battlesnake_id: string }>(
      `INSERT INTO battlesnakes (user_id, name, url, visibility)
       VALUES ($1, 'Not Yours', 'http://127.0.0.1:9/unreachable', 'public') RETURNING battlesnake_id`,
      [other.user_id]
    );
    const start = `/battlesnakes/${snake.battlesnake_id}/test`;
    const results = `${start}/00000000-0000-4000-8000-000000000000`;

    try {
      expect((await request.post(start, { maxRedirects: 0 })).status()).toBe(401);
      expect((await request.get(results, { maxRedirects: 0 })).status()).toBe(401);
      expect((await authenticatedPage.request.post(start, { maxRedirects: 0 })).status()).toBe(403);
      expect((await authenticatedPage.request.get(results, { maxRedirects: 0 })).status()).toBe(403);
      const runs = await query('SELECT 1 FROM snake_test_runs WHERE battlesnake_id = $1', [
        snake.battlesnake_id,
      ]);
      expect(runs).toHaveLength(0);
    } finally {
      await query('DELETE FROM battlesnakes WHERE battlesnake_id = $1', [snake.battlesnake_id]);
      await query('DELETE FROM users WHERE user_id = $1', [other.user_id]);
    }
  });
});

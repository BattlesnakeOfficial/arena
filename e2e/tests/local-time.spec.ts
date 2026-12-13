import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

// Game history timestamps are rendered as labelled UTC by the server and
// rewritten into the viewer's timezone by local-time.js.
test.use({ timezoneId: 'America/Los_Angeles' });

test('snake profile game history shows times in the viewer timezone', async ({
  authenticatedPage,
  mockUser,
}) => {
  const name = `Local Time ${Date.now()}`;
  const [snake] = await query<{ battlesnake_id: string }>(
    `INSERT INTO battlesnakes (user_id, name, url, visibility)
     SELECT user_id, $2, 'https://example.com/local-time', 'public'
     FROM users WHERE username = $1
     RETURNING battlesnake_id`,
    [mockUser.login, name],
  );
  // 2026-12-12 19:24 UTC is 11:24 in Los Angeles (PST, UTC-8).
  const [game] = await query<{ game_id: string }>(
    `INSERT INTO games (board_size, game_type, status, created_at)
     VALUES ('11x11', 'Standard', 'finished', '2026-12-12T19:24:00Z')
     RETURNING game_id`,
  );
  await query(
    'INSERT INTO game_battlesnakes (game_id, battlesnake_id, placement) VALUES ($1, $2, 1)',
    [game.game_id, snake.battlesnake_id],
  );

  try {
    await authenticatedPage.goto(`/battlesnakes/${snake.battlesnake_id}/profile`);
    const when = authenticatedPage.locator('td.when time[data-local-time]').first();
    await expect(when).toHaveText('Dec 1211:24');
    await expect(when.locator('.sub')).toHaveText('11:24');
    await expect(when).toHaveAttribute('title', '2026-12-12 19:24 UTC');
  } finally {
    await query('DELETE FROM game_battlesnakes WHERE game_id = $1', [game.game_id]);
    await query('DELETE FROM games WHERE game_id = $1', [game.game_id]);
    await query('DELETE FROM battlesnakes WHERE battlesnake_id = $1', [snake.battlesnake_id]);
  }
});

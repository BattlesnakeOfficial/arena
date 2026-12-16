import { test as base, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

type ScheduledFinal = {
  tournamentId: string;
  match: { match_id: string };
  snakes: { battlesnake_id: string; name: string }[];
};

const test = base.extend<{ scheduledFinal: ScheduledFinal }>({
  scheduledFinal: async ({ authenticatedPage, mockUser }, use, testInfo) => {
    const name = `Live Refresh Tournament ${testInfo.workerIndex} ${Date.now()}`;
    let tournamentId: string | undefined;

    try {
      const [user] = await query<{ user_id: string }>(
        'SELECT user_id FROM users WHERE username = $1',
        [mockUser.login]
      );
      // Private fixture snakes: public ones can leak into unrelated opponent
      // lists on the shared E2E database.
      const snakes = await query<ScheduledFinal['snakes'][number]>(
        `INSERT INTO battlesnakes (user_id, name, url, visibility)
         VALUES ($1, $2, 'https://example.com/tournament-one', 'private'),
                ($1, $3, 'https://example.com/tournament-two', 'private')
         RETURNING battlesnake_id, name`,
        [user.user_id, `${name} Snake 1`, `${name} Snake 2`]
      );
      const [tournament] = await query<{ tournament_id: string }>(
        `INSERT INTO tournaments (name, user_id, status, current_round, visibility)
         VALUES ($1, $2, 'in_progress', 1, 'public') RETURNING tournament_id`,
        [name, user.user_id]
      );
      tournamentId = tournament.tournament_id;
      for (let index = 0; index < snakes.length; index++) {
        await query(
          `INSERT INTO tournament_registrations
             (tournament_id, battlesnake_id, user_id, seed)
           VALUES ($1, $2, $3, $4)`,
          [tournamentId, snakes[index].battlesnake_id, user.user_id, index + 1]
        );
      }
      const [match] = await query<ScheduledFinal['match']>(
        `INSERT INTO tournament_matches
           (tournament_id, round, position, visual_column, visual_row)
         VALUES ($1, 1, 0, 0, 0) RETURNING match_id`,
        [tournamentId]
      );
      for (let index = 0; index < snakes.length; index++) {
        await query(
          `INSERT INTO match_participants
             (match_id, slot, battlesnake_id, participant_type, seed_position)
           VALUES ($1, $2::smallint, $3, 'seed', $2::integer)`,
          [match.match_id, index + 1, snakes[index].battlesnake_id]
        );
      }

      await authenticatedPage.goto(`/tournaments/${tournamentId}?watch_round=1`);
      await use({ tournamentId, match, snakes });
    } finally {
      if (tournamentId) await query('DELETE FROM tournaments WHERE tournament_id = $1', [tournamentId]);
    }
  },
});

test.describe('Tournament Pages', () => {
  test('the owner can cancel an in-progress tournament with a scheduled final', async ({
    authenticatedPage,
    scheduledFinal,
  }) => {
    const { tournamentId, match } = scheduledFinal;
    await expect(authenticatedPage.getByText('Final · scheduled')).toBeVisible();

    let confirmation: string | undefined;
    authenticatedPage.once('dialog', async (dialog) => {
      confirmation = dialog.type();
      await dialog.accept();
    });
    await authenticatedPage.getByRole('button', { name: 'Cancel Tournament' }).click();
    expect(confirmation).toBe('confirm');
    await expect(authenticatedPage.getByText('Canceled', { exact: true })).toBeVisible();
    await expect(
      authenticatedPage.getByRole('heading', { name: 'Owner Controls', includeHidden: true })
    ).toHaveCount(0);

    const rows = await query(
      `SELECT t.status, m.status AS match_status
         FROM tournaments t
         JOIN tournament_matches m ON m.tournament_id = t.tournament_id
        WHERE t.tournament_id = $1 AND m.match_id = $2`,
      [tournamentId, match.match_id]
    );
    expect(rows).toEqual([{ status: 'canceled', match_status: 'canceled' }]);
  });

  test('a live tournament refreshes through scheduled, live, and terminal states', async ({
    authenticatedPage,
    scheduledFinal,
  }, testInfo) => {
    const { tournamentId, match, snakes } = scheduledFinal;
    await expect(authenticatedPage.getByText('Final · scheduled')).toBeVisible();
    await expect(authenticatedPage.locator('[data-live-page-refresh]')).toHaveCount(1);
    // While the bracket is still live, the owner can still act on the
    // tournament.
    await expect(
      authenticatedPage.getByRole('heading', { name: 'Owner Controls' })
    ).toBeVisible();
    await expect(
      authenticatedPage.getByRole('button', { name: 'Cancel Tournament' })
    ).toBeVisible();

    await query("UPDATE tournament_matches SET status = 'in_progress' WHERE match_id = $1", [match.match_id]);
    await expect(authenticatedPage.getByText('Final · live')).toBeVisible({ timeout: 10_000 });

    await query(
      "UPDATE tournament_matches SET status = 'completed', winner_id = $2 WHERE match_id = $1",
      [match.match_id, snakes[0].battlesnake_id]
    );
    await query("UPDATE tournaments SET status = 'completed' WHERE tournament_id = $1", [tournamentId]);
    await expect(authenticatedPage.getByText('Completed', { exact: true })).toBeVisible({ timeout: 10_000 });
    await expect(authenticatedPage.locator('[data-live-page-refresh]')).toHaveCount(0);

    // Completed is terminal: the owner sees the bracket and champion, with
    // no Cancel Tournament form and no empty Owner Controls panel.
    const expectCompletedOwnerView = async () => {
      await expect(authenticatedPage.getByText('Completed', { exact: true })).toBeVisible();
      const bracket = authenticatedPage.getByRole('region', { name: 'Tournament bracket' });
      await expect(bracket).toBeVisible();
      // Scoped to the champion: the winner's name also appears in the final.
      await expect(bracket.locator('.champ.crowned .who')).toHaveText(snakes[0].name);
      await expect(
        authenticatedPage.getByRole('heading', { name: 'Owner Controls', includeHidden: true })
      ).toHaveCount(0);
      await expect(
        authenticatedPage.getByRole('button', { name: 'Cancel Tournament', includeHidden: true })
      ).toHaveCount(0);
      await expect(
        authenticatedPage.locator(
          `form[action="/tournaments/${tournamentId}/status"] ` +
            `input[name="action"][value="cancel"]`
        )
      ).toHaveCount(0);
    };

    await authenticatedPage.setViewportSize({ width: 375, height: 812 });
    await expectCompletedOwnerView();

    // Capture the clean completed owner view at phone width: the champion
    // sits inside the horizontally scrollable bracket.
    const champion = authenticatedPage
      .getByRole('region', { name: 'Tournament bracket' })
      .locator('.champ.crowned .who');
    await champion.scrollIntoViewIfNeeded();
    const shot = testInfo.outputPath('completed-owner-375.png');
    await authenticatedPage.screenshot({ path: shot, fullPage: true });
    await testInfo.attach('completed-owner-375', { path: shot, contentType: 'image/png' });

    // A stale or direct owner cancel POST after completion is rejected.
    const origin = new URL(authenticatedPage.url()).origin;
    const response = await authenticatedPage.request.post(
      `/tournaments/${tournamentId}/status`,
      {
        form: { action: 'cancel' },
        headers: { Origin: origin },
        maxRedirects: 0,
      }
    );
    expect(response.status()).toBe(303);
    expect(response.headers()['location']).toBe(`/tournaments/${tournamentId}`);

    // The redirected GET shows the flash: the redirect alone does not
    // prove the refusal.
    await authenticatedPage.goto(`/tournaments/${tournamentId}`);
    await expect(
      authenticatedPage.getByText('Cannot move tournament from completed to canceled')
    ).toBeVisible();
    await expectCompletedOwnerView();

    // The database agrees: status stays completed and the result stands.
    const rows = await query<{ status: string; match_status: string; winner_id: string }>(
      `SELECT t.status AS status, m.status AS match_status, m.winner_id
         FROM tournaments t
         JOIN tournament_matches m ON m.tournament_id = t.tournament_id
        WHERE t.tournament_id = $1 AND m.match_id = $2`,
      [tournamentId, match.match_id]
    );
    expect(rows).toHaveLength(1);
    expect(rows[0].status).toBe('completed');
    expect(rows[0].match_status).toBe('completed');
    expect(rows[0].winner_id).toBe(snakes[0].battlesnake_id);
  });
});

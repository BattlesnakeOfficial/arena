import { randomUUID } from 'node:crypto';
import { test, expect, createMockUser } from '../fixtures/test';
import { query } from '../fixtures/db';

test.describe('Missing pages', () => {
  test('public resource links return a navigable 404', async ({ page }) => {
    const id = randomUUID();
    for (const path of [
      `/users/missing-${id}`,
      `/users/missing/${id}`,
      `/games/${id}`,
      `/battlesnakes/${id}/profile`,
      '/battlesnakes/not-a-uuid/profile',
      `/leaderboards/${id}`,
      `/leaderboards/${id}/entries/${id}`,
      `/tournaments/${id}`,
    ]) {
      const response = await page.goto(path);
      expect(response?.status(), path).toBe(404);
      await expect(page.getByRole('heading', { name: '404 — Page not found' })).toBeVisible();
      await expect(page.getByRole('link', { name: 'Back to Home', exact: true })).toHaveAttribute('href', '/');
    }
    await page.getByRole('link', { name: 'Back to Home', exact: true }).click();
    await expect(page).toHaveURL('/');

    // The HTML recovery must not change the board viewer API's response type.
    const api = await page.request.get(`/api/games/${id}`);
    expect(api.status()).toBe(404);
    expect(api.headers()['content-type'] ?? '').not.toContain('text/html');
  });

  test('another player cannot distinguish a private builder from a missing one', async ({ authenticatedPage, loginAsUser }) => {
    await authenticatedPage.goto('/games/new');
    const otherPlayersFlow = new URL(authenticatedPage.url()).pathname;
    await loginAsUser(authenticatedPage, createMockUser('outsider'));

    const existing = await authenticatedPage.goto(otherPlayersFlow);
    expect(existing?.status()).toBe(404);
    const existingBody = await authenticatedPage.locator('main').innerText();
    const missing = await authenticatedPage.goto(`/games/flow/${randomUUID()}`);
    expect(missing?.status()).toBe(404);
    expect(await authenticatedPage.locator('main').innerText()).toBe(existingBody);
    await authenticatedPage.getByRole('link', { name: 'Start a new game', exact: true }).click();
    await expect(authenticatedPage.getByRole('heading', { name: 'Create New Game' })).toBeVisible();
    expect(new URL(authenticatedPage.url()).pathname).not.toBe(otherPlayersFlow);
  });

  test('unlisted tournaments show signed-out visitors only a sign-in prompt', async ({ authenticatedPage: _owner, mockUser, page }) => {
    const [tournament] = await query<{ tournament_id: string }>(
      `INSERT INTO tournaments (user_id, name, description, visibility)
       SELECT user_id, 'Unlisted tournament test', 'Unlisted secret description', 'participants_only'
       FROM users WHERE github_login = $1 RETURNING tournament_id`,
      [mockUser.login],
    );
    // Anonymous page has no session: name + sign-in prompt, nothing else.
    const unlisted = await page.goto(`/tournaments/${tournament.tournament_id}`);
    expect(unlisted?.status()).toBe(200);
    await expect(page.getByRole('heading', { name: 'Unlisted tournament test' })).toBeVisible();
    await expect(page.getByText('Sign in to view and join this tournament')).toBeVisible();
    await expect(page.getByRole('link', { name: 'Sign in with GitHub' }).last()).toHaveAttribute(
      'href',
      `/tournaments/${tournament.tournament_id}/sign-in`,
    );
    await expect(page.locator('meta[name="robots"]')).toHaveAttribute('content', 'noindex');
    const main = await page.locator('main').innerText();
    expect(main).not.toContain('Unlisted secret description');
    expect(main).not.toContain(mockUser.login);
    expect(main).not.toContain('Registered Snakes');

    // Missing tournaments still 404.
    const missing = await page.goto(`/tournaments/${randomUUID()}`);
    expect(missing?.status()).toBe(404);
  });
});

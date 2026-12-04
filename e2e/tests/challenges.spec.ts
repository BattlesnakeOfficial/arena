import { test, expect } from '../fixtures/test';

test.describe('Challenges surface', () => {
  // The listing-404 and nav-link-absence checks that used to live here
  // pinned the empty PRODUCTION registry and went red at
  // 2027-01-01T17:00Z (DEV-2742). Their pre-release/post-release
  // behavior is pinned at the pure level instead:
  // `production_registry_listing_before_and_after_release` and
  // `challenges_listing_body` in server/src/routes/challenges.rs.
  test('missing challenge routes 404 forever', async ({ page }) => {
    const detail = await page.goto('/challenges/not-a-slug');
    expect(detail?.status()).toBe(404);
    await expect(page.getByRole('heading', { name: '404 — Page not found' })).toBeVisible();

    // GET on the start route is the branded 404 too (not a bare 405).
    const start = await page.goto('/challenges/not-a-slug/start');
    expect(start?.status()).toBe(404);
  });

  test('API challenge start is a plain 404 for a missing slug', async ({ authenticatedPage }) => {
    const response = await authenticatedPage.request.post('/api/challenges/not-a-slug/start', {
      data: { snake: '00000000-0000-4000-8000-000000000000' },
    });
    expect(response.status()).toBe(404);
    expect(await response.text()).toBe('Challenge not found');
  });
});

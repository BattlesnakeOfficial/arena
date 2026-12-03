import { test, expect } from '../fixtures/test';

test.describe('Challenges surface', () => {
  // valid only while PRODUCTION has nothing live; DEV-2742 must convert
  test('no challenge surface exists before the first release', async ({ page }) => {
    const listing = await page.goto('/challenges');
    expect(listing?.status()).toBe(404);
    await expect(page.getByRole('heading', { name: '404 — Page not found' })).toBeVisible();

    const detail = await page.goto('/challenges/not-a-slug');
    expect(detail?.status()).toBe(404);

    // GET on the start route is the branded 404 too (not a bare 405).
    const start = await page.goto('/challenges/not-a-slug/start');
    expect(start?.status()).toBe(404);

    await page.goto('/');
    // valid only while PRODUCTION has nothing live; DEV-2742 must convert
    await expect(page.getByRole('link', { name: 'Challenges' })).toHaveCount(0);
  });

  test('API challenge start is a plain 404 before the first release', async ({ authenticatedPage }) => {
    const response = await authenticatedPage.request.post('/api/challenges/not-a-slug/start', {
      data: { snake: '00000000-0000-4000-8000-000000000000' },
    });
    expect(response.status()).toBe(404);
    expect(await response.text()).toBe('Challenge not found');
  });
});

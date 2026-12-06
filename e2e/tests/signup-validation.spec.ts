import { test, expect } from '../fixtures/test';

test('signup shows the server validation error', async ({ page }) => {
  await page.goto('/signup');
  await page.locator('#signup-username').fill('admin');
  await page.locator('#signup-email').fill('player@example.com');
  await page.locator('#passkey-signup-btn').click();

  await expect(page.locator('#passkey-error')).toHaveText('That username is reserved.');
});

test('a double click starts only one signup ceremony', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'credentials', {
      configurable: true,
      value: { create: () => new Promise<never>(() => {}) },
    });
  });

  let starts = 0;
  await page.route('**/signup/passkey/start', async (route) => {
    starts += 1;
    const response = await route.fetch();
    await route.fulfill({ response });
  });

  await page.goto('/signup');
  await page.locator('#signup-username').fill('double-click-player');
  await page.locator('#signup-email').fill('double-click@example.com');
  await page.locator('#passkey-signup-btn').dblclick();
  await page.waitForTimeout(500);

  expect(starts).toBe(1);
});

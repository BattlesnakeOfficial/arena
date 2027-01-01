import type { Page, TestInfo } from '@playwright/test';
import { test, expect } from '../fixtures/test';

const VIEWPORTS = [
  { width: 375, height: 812 },
  { width: 1280, height: 900 },
];

async function capture(page: Page, testInfo: TestInfo, name: string) {
  const path = testInfo.outputPath(`${name}.png`);
  await page.screenshot({ path, fullPage: true });
  await testInfo.attach(name, { path, contentType: 'image/png' });
}

async function expectNoSidewaysScroll(page: Page, width: number) {
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
}

for (const viewport of VIEWPORTS) {
  const { width } = viewport;

  test(`signup shows the age note with the button at ${width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize(viewport);
    await page.goto('/signup');

    const note = page.locator('#signup-age-note');
    await expect(note).toHaveText(
      "By creating an account, you confirm you're 13 or older and agree to the Terms.",
    );
    await expect(note.getByRole('link', { name: 'Terms', exact: true })).toHaveAttribute('href', '/terms');

    // Scroll once, then check both: they have to fit on screen together.
    await note.scrollIntoViewIfNeeded();
    await expect(page.locator('#passkey-signup-btn')).toBeInViewport({ ratio: 1 });
    await expect(note).toBeInViewport({ ratio: 1 });
    await expectNoSidewaysScroll(page, width);
    await capture(page, testInfo, `signup-${width}`);
  });

  test(`terms state the minimum age at ${width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize(viewport);
    await page.goto('/terms');

    await expect(
      page.getByText('You must be at least 13 to have a Battlesnake account.', { exact: true }),
    ).toBeVisible();
    await expectNoSidewaysScroll(page, width);
    await capture(page, testInfo, `terms-${width}`);
  });

  test(`privacy policy covers children under 13 at ${width}px`, async ({ page }, testInfo) => {
    await page.setViewportSize(viewport);
    await page.goto('/privacy');

    await expect(page.getByRole('heading', { name: 'Children Under 13', exact: true })).toBeVisible();
    await expectNoSidewaysScroll(page, width);
    await capture(page, testInfo, `privacy-${width}`);
  });
}

test('a signup error fits on a phone screen with the button and age note', async ({ page }, testInfo) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await page.goto('/signup');
  await page.locator('#signup-username').fill('admin');
  await page.locator('#signup-email').fill('player@example.com');
  await page.locator('#passkey-signup-btn').click();

  // The error pushes the button and note down, so wait for it before scrolling.
  const error = page.locator('#passkey-error');
  await expect(error).toHaveText('That username is reserved.');
  const note = page.locator('#signup-age-note');
  await note.scrollIntoViewIfNeeded();
  await expect(error).toBeInViewport({ ratio: 1 });
  await expect(page.locator('#passkey-signup-btn')).toBeInViewport({ ratio: 1 });
  await expect(note).toBeInViewport({ ratio: 1 });
  await capture(page, testInfo, 'signup-error-375');
});

import { test, expect, type Page } from '@playwright/test';

// The player docs under /docs, signed out: pages fit a phone, the navigation
// works in both layouts, and links land on the right heading.

const PHONE = { width: 375, height: 812 };
const DESKTOP = { width: 1280, height: 900 };

test.beforeEach(async ({ page }) => {
  // Only the frames' boxes matter here, not YouTube itself.
  await page.route(/^https:\/\/www\.youtube\.com\//, (route) => route.abort());
});

async function openDocs(page: Page, path: string) {
  const response = await page.goto(path);
  expect(response?.status(), path).toBe(200);
  await expect(page.getByTestId('docs-body'), path).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
}

test.describe('Docs on a phone', () => {
  test.use({ viewport: PHONE });

  test('every page fits the screen', async ({ page }) => {
    test.setTimeout(180_000);
    await openDocs(page, '/docs');
    const paths = await page
      .locator('.docs-sidebar a[href^="/docs"]:not([href="/docs/api"])')
      .evaluateAll((links) => links.map((link) => link.getAttribute('href') as string));
    // 27 pages and 2 section listings.
    expect(new Set(paths).size).toBe(29);

    for (const path of paths) {
      await openDocs(page, path);
      expect(await page.evaluate(() => document.documentElement.scrollWidth), path).toBeLessThanOrEqual(PHONE.width);
      // Tables and code may scroll inside their own box, but the box fits.
      const tooWide = await page
        .getByTestId('docs-body')
        .locator('.table-scroll, pre, img, iframe')
        .evaluateAll(
          (boxes, width) =>
            boxes
              .map((box) => ({ html: box.outerHTML.slice(0, 80), right: box.getBoundingClientRect().right }))
              .filter((box) => box.right > width + 0.5),
          PHONE.width,
        );
      expect(tooWide, path).toEqual([]);
    }
  });

  test('table columns never split a word', async ({ page }) => {
    await openDocs(page, '/docs/api/objects/board');
    const type = page.getByTestId('docs-body').getByRole('cell', { name: 'integer', exact: true }).first();
    const lines = await type.evaluate((cell) => {
      const range = document.createRange();
      range.selectNodeContents(cell);
      return new Set([...range.getClientRects()].map((rect) => rect.top)).size;
    });
    expect(lines).toBe(1);
  });

  test('the menu opens and navigates', async ({ page }) => {
    await openDocs(page, '/docs');
    await expect(page.locator('.docs-sidebar')).toBeHidden();
    const menu = page.locator('.docs-menu');
    const rules = menu.getByRole('link', { name: 'Game Rules', exact: true });
    await expect(rules).toBeHidden();

    await menu.getByText('Docs menu').click();
    await expect(rules).toBeVisible();
    expect((await rules.boundingBox())?.height).toBeGreaterThanOrEqual(44);
    await rules.click();
    await expect(page).toHaveURL(/\/docs\/rules$/);
    await expect(page.getByTestId('docs-body').getByRole('heading', { level: 1 })).toHaveText('Game Rules');
  });

  for (const path of ['/docs/quickstart', '/docs/guides/tournaments']) {
    test(`the video on ${path} fits`, async ({ page }) => {
      await openDocs(page, path);
      const video = page.getByTestId('docs-body').locator('iframe.video');
      await expect(video).toHaveCount(1);
      const box = await video.boundingBox();
      expect(box).not.toBeNull();
      if (!box) return;
      expect(box.x).toBeGreaterThanOrEqual(0);
      expect(box.x + box.width).toBeLessThanOrEqual(PHONE.width);
      expect(box.width / box.height).toBeCloseTo(16 / 9, 1);
    });
  }
});

test.describe('Docs on desktop', () => {
  test.use({ viewport: DESKTOP });

  test('the sidebar marks the current page and tells the two APIs apart', async ({ page }) => {
    await openDocs(page, '/docs/rules');
    await expect(page.locator('.docs-menu')).toBeHidden();
    const sidebar = page.locator('.docs-sidebar');
    await expect(sidebar.locator('[aria-current="page"]')).toHaveText('Game Rules');

    await sidebar.getByRole('link', { name: 'Introduction', exact: true }).click();
    await expect(page).toHaveURL(/\/docs\/api\/introduction$/);
    await expect(sidebar.locator('[aria-current="page"]')).toHaveText('Introduction');

    await sidebar.getByRole('link', { name: 'REST API Reference', exact: true }).click();
    await expect(page).toHaveURL(/\/docs\/api$/);
    await expect(page.getByTestId('api-docs')).toBeVisible();
  });

  test('a link to a heading lands on it', async ({ page }) => {
    await openDocs(page, '/docs/maps/royale');
    await page.getByTestId('docs-body').getByRole('link', { name: 'Hazards', exact: true }).click();
    await expect(page).toHaveURL(/\/docs\/rules#hazards$/);
    const heading = page.locator('#hazards');
    await expect(heading).toHaveText('Hazards');
    await expect(heading).toBeInViewport();
  });

  test('black icons stay visible in dark mode', async ({ page }) => {
    await page.emulateMedia({ colorScheme: 'dark' });
    await openDocs(page, '/docs/starter-projects');
    await expect(page.locator('html')).toHaveAttribute('data-app-theme', 'dark');
    const icon = page.getByTestId('docs-body').locator('img[src*="/docs/icons/rust"]');
    await expect(icon).toHaveCSS('background-color', 'rgb(244, 241, 235)');
    await expect(icon).toHaveCSS('width', '20px');
    await page.emulateMedia({ colorScheme: 'light' });
  });
});

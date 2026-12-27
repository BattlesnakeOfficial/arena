import { test, expect } from '../fixtures/test';

test.describe('Battlesnake List', () => {
  test('displays empty state when user has no battlesnakes', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/battlesnakes');

    await expect(authenticatedPage.getByRole('heading', { name: 'Your Battlesnakes' })).toBeVisible();
    await expect(authenticatedPage.getByText("You don't have any battlesnakes yet.")).toBeVisible();
  });

  test('displays battlesnakes after creation', async ({ authenticatedPage }) => {
    const uniqueName = `List Test Snake ${Date.now()}`;

    // First create a battlesnake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(uniqueName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/snake');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Should be on the list page
    await expect(authenticatedPage).toHaveURL('/battlesnakes');

    // Battlesnake should appear in the table with its URL masked until revealed
    await expect(authenticatedPage.getByText(uniqueName)).toBeVisible();
    const row = authenticatedPage.locator('tr', { hasText: uniqueName });
    await expect(row.getByText('https://example.com/snake')).toBeHidden();
    await row.getByRole('button', { name: 'Show server URL' }).click();
    await expect(row.getByRole('link', { name: 'https://example.com/snake' })).toBeVisible();
    await expect(authenticatedPage.getByText('Public')).toBeVisible();
  });

  test('reveals URLs in place and preserves original link/plain-text behavior', async ({ authenticatedPage }) => {
    const uniqueName = `Reveal Test Snake ${Date.now()}`;
    const snakeUrl = 'https://example.com/reveal-test';

    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(uniqueName);
    await authenticatedPage.getByLabel('URL').fill(snakeUrl);
    await authenticatedPage.getByLabel('Visibility').selectOption('private');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();
    await expect(authenticatedPage).toHaveURL('/battlesnakes');

    // /battlesnakes: main rendered an external link; reveal restores that.
    const row = authenticatedPage.locator('tr', { hasText: uniqueName });
    await expect(row.getByText(snakeUrl)).toBeHidden();
    await row.getByRole('button', { name: 'Show server URL' }).click();
    const link = row.getByRole('link', { name: snakeUrl });
    await expect(link).toBeVisible();
    await expect(link).toHaveAttribute('href', snakeUrl);
    await expect(link).toHaveAttribute('target', '_blank');
    await expect(link).toHaveAttribute('rel', 'noopener');

    // Game builder: main rendered plain text; reveal must not create a link.
    await authenticatedPage.goto('/games/new');
    const builderRow = authenticatedPage.locator('.gc-row', { hasText: uniqueName });
    await builderRow.getByRole('button', { name: 'Show server URL' }).click();
    const builderValue = builderRow.locator('.gc-url .secret-url-value');
    await expect(builderValue).toHaveText(snakeUrl);
    await expect(builderValue).toHaveJSProperty('tagName', 'SPAN');
    await expect(builderRow.getByRole('link', { name: snakeUrl })).toHaveCount(0);

    // Home: URL was plain text inside the row link to the snake profile.
    await authenticatedPage.goto('/');
    const homeRow = authenticatedPage.locator('a.srow', { hasText: uniqueName });
    await homeRow.getByRole('button', { name: 'Show server URL' }).click();
    await expect(authenticatedPage).toHaveURL('/');
    const homeValue = homeRow.locator('.secret-url-value');
    await expect(homeValue).toHaveText(snakeUrl);
    await expect(homeValue).toHaveJSProperty('tagName', 'SPAN');
    await homeValue.click();
    await expect(authenticatedPage).toHaveURL(/\/battlesnakes\/[^/]+\/profile$/);
  });

  test('shows correct visibility badges', async ({ authenticatedPage }) => {
    const publicName = `Public Snake ${Date.now()}`;
    const privateName = `Private Snake ${Date.now()}`;

    // Create a public snake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(publicName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/public');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();
    await expect(authenticatedPage).toHaveURL('/battlesnakes');

    // Create a private snake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(privateName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/private');
    await authenticatedPage.getByLabel('Visibility').selectOption('private');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();
    await expect(authenticatedPage).toHaveURL('/battlesnakes');

    // Both should be visible with correct badges
    const publicRow = authenticatedPage.locator('tr', { hasText: publicName });
    const privateRow = authenticatedPage.locator('tr', { hasText: privateName });

    // Check for badge elements specifically (they have the badge class)
    await expect(publicRow.locator('.badge', { hasText: 'Public' })).toBeVisible();
    await expect(privateRow.locator('.badge', { hasText: 'Private' })).toBeVisible();
  });

  test('shows edit and delete buttons for each snake', async ({ authenticatedPage }) => {
    const uniqueName = `Actions Test Snake ${Date.now()}`;

    // Create a snake
    await authenticatedPage.goto('/battlesnakes/new');
    await authenticatedPage.getByLabel('Name').fill(uniqueName);
    await authenticatedPage.getByLabel('URL').fill('https://example.com/actions');
    await authenticatedPage.getByLabel('Visibility').selectOption('public');
    await authenticatedPage.getByRole('button', { name: 'Create Battlesnake' }).click();

    // Find the row with our snake
    const snakeRow = authenticatedPage.locator('tr', { hasText: uniqueName });

    // Should have Edit and Delete buttons
    await expect(snakeRow.getByRole('link', { name: 'Edit' })).toBeVisible();
    await expect(snakeRow.getByRole('button', { name: 'Delete' })).toBeVisible();
  });

  test('has Add New Battlesnake button', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/battlesnakes');

    const addButton = authenticatedPage.getByRole('link', { name: 'Add New Battlesnake' });
    await expect(addButton).toBeVisible();
    await expect(addButton).toHaveAttribute('href', '/battlesnakes/new');
  });

  test('list page requires authentication', async ({ page }) => {
    const response = await page.goto('/battlesnakes');
    expect(response?.status()).toBe(401);
  });
});

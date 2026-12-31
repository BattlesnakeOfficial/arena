import { test, expect } from '../fixtures/test';
import { query } from '../fixtures/db';

test.describe('Profile Page', () => {
  test('displays user information', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.route('https://example.com/avatar.png', route => route.fulfill({
      contentType: 'image/png',
      body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M/wHwAF/gL+XbK3AAAAAElFTkSuQmCC', 'base64'),
    }));
    await authenticatedPage.goto('/me');

    // Should show profile heading
    await expect(authenticatedPage.getByRole('heading', { name: 'My Profile' })).toBeVisible();

    // Should show user's GitHub login
    await expect(authenticatedPage.getByRole('heading', { name: mockUser.login })).toBeVisible();

    // Should show avatar image
    const avatar = authenticatedPage.locator('.profile-head .user-avatar.avatar');
    await expect(avatar).toBeVisible();
    await expect.poll(() => avatar.locator('img').evaluate((image: HTMLImageElement) => image.naturalWidth)).toBeGreaterThan(0);

    // Should show Account Details section
    await expect(authenticatedPage.getByRole('heading', { name: 'Account Details' })).toBeVisible();
    await expect(authenticatedPage.getByText(/GitHub ID:/)).toBeVisible();
    await expect(authenticatedPage.getByText(/Account created:/)).toBeVisible();
    await expect(authenticatedPage.getByText(/Last updated:/)).toBeVisible();
  });

  test('shows user name and email when available', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.goto('/me');

    // Mock user has name and email set
    await expect(authenticatedPage.getByText(mockUser.name)).toBeVisible();
    await expect(authenticatedPage.getByText(mockUser.email)).toBeVisible();
  });

  test('Manage Battlesnakes link navigates to battlesnakes list', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/me');

    await authenticatedPage.getByRole('link', { name: 'Manage Battlesnakes' }).click();

    await expect(authenticatedPage).toHaveURL('/battlesnakes');
    await expect(authenticatedPage.getByRole('heading', { name: 'Your Battlesnakes' })).toBeVisible();
  });

  test('Create New Game link navigates to game flow', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/me');

    await authenticatedPage.getByRole('link', { name: 'Create New Game' }).click();

    // Should redirect to a game flow page with UUID
    await expect(authenticatedPage).toHaveURL(/\/games\/flow\/[0-9a-f-]+$/);
    await expect(authenticatedPage.getByRole('heading', { name: 'Create New Game' })).toBeVisible();
  });

  test('Back to Home link navigates to homepage', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/me');

    await authenticatedPage.getByRole('link', { name: 'Back to Home' }).click();

    await expect(authenticatedPage).toHaveURL('/');
    // Authenticated home leads with a personalized welcome (redesign slice 4)
    await expect(authenticatedPage.getByRole('heading', { name: /Welcome,/ })).toBeVisible();
  });

  test('Logout link logs out the user', async ({ authenticatedPage }) => {
    await authenticatedPage.goto('/me');

    await authenticatedPage.getByRole('link', { name: 'Logout' }).click();

    // Should redirect to homepage
    await expect(authenticatedPage).toHaveURL('/');

    // Should show the logged-out hero sign-in CTA (scoped to main; nav has its own)
    await expect(authenticatedPage.locator('main').getByRole('link', { name: 'Sign in', exact: true })).toBeVisible();
  });

  test('profile page requires authentication', async ({ page }) => {
    const response = await page.goto('/me');
    expect(response?.status()).toBe(401);
  });

  test('notification email controls fit a 375px viewport with pending and no-recipient states', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.setViewportSize({ width: 375, height: 812 });
    await query('UPDATE github_identities SET github_email = NULL WHERE user_id = (SELECT user_id FROM users WHERE username = $1)', [mockUser.login]);
    await authenticatedPage.goto('/me');
    const input = authenticatedPage.getByRole('textbox', { name: 'Notification email' });
    await expect(input).toBeVisible();
    await expect(authenticatedPage.getByText('Add an email to get notifications')).toBeVisible();
    await input.fill('pending@example.com');
    await authenticatedPage.getByRole('button', { name: 'Save', exact: true }).click();
    await expect(authenticatedPage.getByText(/pending confirmation/)).toBeVisible();
    await expect(authenticatedPage.getByText('Add an email to get notifications')).toBeVisible();
    for (const control of [input, authenticatedPage.getByRole('button', { name: 'Save', exact: true }), authenticatedPage.getByRole('button', { name: 'Resend' }), authenticatedPage.getByRole('button', { name: 'Clear' })]) {
      const box = await control.boundingBox();
      expect(box).not.toBeNull();
      expect(box!.height).toBeGreaterThanOrEqual(44);
      expect(box!.x).toBeGreaterThanOrEqual(0);
      expect(box!.x + box!.width).toBeLessThanOrEqual(375);
      const fontSize = await control.evaluate(element => parseFloat(getComputedStyle(element).fontSize));
      expect(fontSize).toBeGreaterThanOrEqual(16);
    }
    expect(await authenticatedPage.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
    const notifications = authenticatedPage.locator('section.block').filter({ has: authenticatedPage.getByRole('heading', { name: 'Notifications' }) });
    expect(await notifications.evaluate(element => element.scrollWidth)).toBeLessThanOrEqual(await notifications.evaluate(element => element.clientWidth));
    await authenticatedPage.screenshot({ path: 'test-results/notification-email-mobile.png', fullPage: true });
  });

  test('notification switches fit every screen, with and without a phone', async ({ authenticatedPage: page, mockUser }, testInfo) => {
    const grid = page.locator('table.notification-grid');
    const section = page.locator('section.block').filter({ has: grid });
    const checkLayouts = async (label: string, columns: string[]) => {
      for (const theme of ['light', 'dark']) {
        await query('UPDATE users SET site_theme = $1 WHERE username = $2', [theme, mockUser.login]);
        for (const [device, width, height] of [['375px', 375, 812], ['desktop', 1280, 900]] as const) {
          await page.setViewportSize({ width, height });
          await page.goto('/me');
          await expect(page.locator('html')).toHaveAttribute('data-app-theme', theme);
          await expect(grid.locator('thead th')).toHaveText(['Notification', ...columns]);
          expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(true);
          expect(await grid.evaluate(table => table.scrollWidth <= table.clientWidth)).toBe(true);
          const switches = grid.getByRole('switch');
          // Four kinds, and one of them has no email.
          await expect(switches).toHaveCount(4 * columns.length - 1);
          const bestRank = grid.getByRole('row').filter({ hasText: 'New best rank' });
          await expect(bestRank.getByRole('cell').nth(columns.indexOf('Email'))).toContainText('Not available');
          await expect(bestRank.getByRole('switch')).toHaveCount(columns.length - 1);
          for (const control of await switches.all()) {
            const box = await control.boundingBox();
            expect(box).not.toBeNull();
            expect(box!.width).toBeGreaterThanOrEqual(44);
            expect(box!.height).toBeGreaterThanOrEqual(44);
            expect(box!.x + box!.width).toBeLessThanOrEqual(width);
          }
          const path = testInfo.outputPath(`notification-switches-${label}-${device}-${theme}.png`);
          await section.screenshot({ path });
          await testInfo.attach(`notification-switches-${label}-${device}-${theme}`, { path, contentType: 'image/png' });
        }
      }
    };

    await checkLayouts('without-phone', ['Website', 'Email']);

    // A phone signed in to the app (the client id is the one in playwright.config.ts).
    await query(`
      INSERT INTO oauth_clients (public_client_id, name, kind)
      VALUES ('e2e-battlesnake-app', 'Battlesnake', 'public') ON CONFLICT DO NOTHING
    `);
    const [grant] = await query<{ id: string; user_id: string }>(`
      INSERT INTO oauth_grants (user_id, oauth_client_id)
      SELECT u.user_id, c.id FROM users u, oauth_clients c
      WHERE u.username = $1 AND c.public_client_id = 'e2e-battlesnake-app'
      RETURNING id, user_id
    `, [mockUser.login]);
    await query(`
      INSERT INTO api_tokens (user_id, token_hash, name, snake_access, oauth_grant_id)
      VALUES ($1, md5($2) || md5($2), 'Battlesnake', 'all', $2::uuid)
    `, [grant.user_id, grant.id]);
    await query(`
      INSERT INTO phones (user_id, oauth_grant_id, push_token, environment)
      VALUES ($1, $2::uuid, md5($3) || md5($3), 'sandbox')
    `, [grant.user_id, grant.id, grant.id]);
    await checkLayouts('with-phone', ['Website', 'Email', 'Phone']);

    const phoneSwitch = grid.getByRole('switch', { name: 'Phone: Snake matchmaking resumed' });
    await expect(phoneSwitch).toHaveAttribute('aria-checked', 'false');
    await phoneSwitch.click();
    await expect(phoneSwitch).toHaveAttribute('aria-checked', 'true');
    await expect(grid.getByRole('switch', { name: 'Email: Snake matchmaking resumed' })).toHaveAttribute('aria-checked', 'true');
  });
});

test.describe('Country picker', () => {
  test('combobox stores an ISO code and shows the flag on the profile', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.goto('/me');

    // The no-JS control is a country select carrying every ISO code.
    const select = authenticatedPage.locator('select#country');
    await expect(select).toBeAttached();
    await expect(select.locator('option[value="CA"]')).toHaveCount(1);

    // The label was repointed at the combobox input by the enhancer.
    const search = authenticatedPage.getByLabel('Country', { exact: true });
    await search.click();
    await search.fill('canad');
    await authenticatedPage.keyboard.press('Enter');
    // Enter commits the highlighted option but must NOT submit the form.
    await expect(authenticatedPage).toHaveURL('/me');
    await expect(search).toHaveValue('Canada');

    await authenticatedPage.getByRole('button', { name: 'Save Changes' }).click();
    await expect(authenticatedPage).toHaveURL('/me');

    const [row] = await query<{ country: string }>(
      'SELECT country FROM users WHERE username = $1',
      [mockUser.login],
    );
    expect(row.country).toBe('CA');

    // The saved profile shows the flag badge and the country name.
    await expect(authenticatedPage.locator('.profile-head img.flag')).toHaveAttribute('alt', 'Canada flag');
    await expect(authenticatedPage.locator('.profile-head .meta')).toContainText('Canada');
  });

  test('combobox exposes arrow navigation through aria-activedescendant', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.goto('/me');

    const search = authenticatedPage.getByLabel('Country', { exact: true });
    await search.click();
    // 'united' matches four countries; the first country match is the
    // default active option (index 0 is "None").
    await search.fill('united');
    const listbox = authenticatedPage.locator('#country-listbox');
    await expect(listbox).toBeVisible();
    await expect(search).toHaveAttribute('aria-expanded', 'true');

    const firstId = await search.getAttribute('aria-activedescendant');
    expect(firstId).toBeTruthy();
    const first = listbox.locator(`#${firstId}`);
    await expect(first).toHaveAttribute('aria-selected', 'true');
    await expect(first).toContainText('United Arab Emirates');

    // ArrowDown moves the highlight: the attribute, aria-selected, and the
    // highlighted option text all follow.
    await authenticatedPage.keyboard.press('ArrowDown');
    const secondId = await search.getAttribute('aria-activedescendant');
    expect(secondId).toBeTruthy();
    expect(secondId).not.toBe(firstId);
    const second = listbox.locator(`#${secondId}`);
    await expect(second).toHaveAttribute('aria-selected', 'true');
    await expect(second).toContainText('United Kingdom');
    await expect(first).not.toHaveAttribute('aria-selected');

    // Options carry stable unique ids.
    const ids = await listbox.locator('[role="option"]').evaluateAll(
      options => options.map(option => option.id),
    );
    expect(new Set(ids).size).toBe(ids.length);

    // Enter commits the highlighted option and closes the list, clearing
    // the attribute.
    await authenticatedPage.keyboard.press('Enter');
    await expect(search).toHaveValue('United Kingdom');
    await expect(search).toHaveAttribute('aria-expanded', 'false');
    expect(await search.getAttribute('aria-activedescendant')).toBeNull();

    await authenticatedPage.getByRole('button', { name: 'Save Changes' }).click();
    await expect(authenticatedPage).toHaveURL('/me');
    const [row] = await query<{ country: string }>(
      'SELECT country FROM users WHERE username = $1',
      [mockUser.login],
    );
    expect(row.country).toBe('GB');
  });

  test('combobox keeps the visible text in sync on blur', async ({ authenticatedPage, mockUser }) => {
    await authenticatedPage.goto('/me');

    const search = authenticatedPage.getByLabel('Country', { exact: true });
    await search.click();
    // Unmatched text can never masquerade as a choice: blurring restores
    // the current selection's display name (empty when unset).
    await search.fill('zzzz-not-a-country');
    await authenticatedPage.getByRole('heading', { name: 'Account Details' }).click();
    await expect(search).toHaveValue('');

    // An exact display-name match commits on blur, so the visible text
    // keeps matching the value the form will submit.
    await search.click();
    await search.fill('Canada');
    await authenticatedPage.getByRole('heading', { name: 'Account Details' }).click();
    await expect(search).toHaveValue('Canada');

    await authenticatedPage.getByRole('button', { name: 'Save Changes' }).click();
    await expect(authenticatedPage).toHaveURL('/me');
    const [row] = await query<{ country: string }>(
      'SELECT country FROM users WHERE username = $1',
      [mockUser.login],
    );
    expect(row.country).toBe('CA');
  });

  test('public profile shows the owner flag and country name', async ({ authenticatedPage, mockUser }) => {
    await query("UPDATE users SET country = 'CA' WHERE username = $1", [mockUser.login]);

    await authenticatedPage.goto(`/users/${mockUser.login}`);
    await expect(authenticatedPage.locator('.profile-head img.flag')).toHaveAttribute('alt', 'Canada flag');
    await expect(authenticatedPage.locator('.profile-head .meta')).toContainText('Canada');
  });
});

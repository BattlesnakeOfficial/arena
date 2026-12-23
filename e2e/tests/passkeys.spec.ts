// Button-only passkey sign-in on /login (DEV-2896): a click on "Sign in
// with passkey" runs exactly one modal credentials.get ceremony (the
// browser's discoverable picker — no username field). The button disables
// itself for the whole ceremony so a double-click cannot start a second
// options request, which would overwrite the server's single challenge
// slot per session.
//
// The WebAuthn surface is stubbed from an init script: every
// navigator.credentials.get call is recorded and never resolves (or
// rejects, when the test asks) — these tests pin the ceremony arming, not
// a completed sign-in. The options endpoint is routed through the real
// server, so the page sees genuine challenges.
import { test, expect } from '../fixtures/test';
import { Page } from '@playwright/test';

interface GetCall {
  mediation?: string;
  hasSignal: boolean;
}

declare global {
  interface Window {
    __passkeyGetCalls: GetCall[];
    __rejectNextGet: boolean;
  }
}

async function getCalls(page: Page): Promise<GetCall[]> {
  return page.evaluate(() => window.__passkeyGetCalls);
}

// Record every navigator.credentials.get call. By default it never
// resolves; while __rejectNextGet is set it rejects with the
// user-cancellation error the real browser surfaces. Must run before the
// page's scripts.
async function stubWebAuthn(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const w = window as unknown as {
      __passkeyGetCalls: Array<{ mediation?: string; hasSignal: boolean }>;
      __rejectNextGet: boolean;
    };
    w.__passkeyGetCalls = [];
    w.__rejectNextGet = false;
    if (!window.PublicKeyCredential) {
      // Browsers without the WebAuthn surface would hide the passkey
      // controls; the login script only checks for its presence.
      (window as unknown as { PublicKeyCredential: unknown }).PublicKeyCredential =
        function PublicKeyCredential() {};
    }
    Object.defineProperty(navigator, 'credentials', {
      configurable: true,
      value: {
        get: (options: { mediation?: string; signal?: AbortSignal }) => {
          w.__passkeyGetCalls.push({
            mediation: options?.mediation,
            hasSignal: !!options?.signal,
          });
          return new Promise<never>((_, reject) => {
            if (w.__rejectNextGet) {
              reject(new DOMException('x', 'NotAllowedError'));
            }
          });
        },
      },
    });
  });
}

test.describe('Passkey login button ceremony', () => {
  test('page load starts no ceremony', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    await page.waitForTimeout(250); // grace for any page-load arming to (wrongly) fire

    expect(optionsRequests).toBe(0);
    expect(await getCalls(page)).toHaveLength(0);
    await expect(page.locator('#login-username')).toHaveCount(0);
    await expect(page.locator('#passkey-login-form input[type="text"]')).toHaveCount(0);
  });

  test('a click runs exactly one modal ceremony', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    await page.click('#passkey-login-btn');

    // The modal request: exactly one options fetch, one get with only
    // publicKey (no mediation, no abort signal).
    await expect.poll(() => getCalls(page).then((calls) => calls.length)).toBe(1);
    expect((await getCalls(page))[0]).toEqual({ mediation: undefined, hasSignal: false });
    expect(optionsRequests).toBe(1);
    await expect(page.locator('#passkey-login-btn')).toBeDisabled();
  });

  test('a second click during a ceremony is ignored', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    let releaseFirst!: () => void;
    const firstHeld = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      if (optionsRequests === 1) await firstHeld; // the click's request stays pending
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    // Two rapid clicks while the options request is held: the first
    // disables the button, so the second must be a no-op.
    await page.evaluate(() => {
      const b = document.getElementById('passkey-login-btn') as HTMLButtonElement;
      b.click();
      b.click();
    });

    await expect.poll(() => optionsRequests).toBe(1);
    releaseFirst();

    await expect.poll(() => getCalls(page).then((calls) => calls.length)).toBe(1);
    await page.waitForTimeout(250); // grace for a (wrong) second ceremony to start

    expect(await getCalls(page)).toHaveLength(1);
    expect(optionsRequests).toBe(1);
  });

  test('a failed ceremony re-enables the button', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    // The stubbed get() rejects with the user-cancellation error.
    await page.evaluate(() => {
      window.__rejectNextGet = true;
    });
    await page.click('#passkey-login-btn');

    await expect(page.locator('#passkey-error')).toContainText('cancelled or timed out');
    await expect(page.locator('#passkey-login-btn')).toBeEnabled();
    expect(await getCalls(page)).toHaveLength(1);
    expect(optionsRequests).toBe(1);
  });
});

test('a resident signup credential opens the same account after cookies are cleared', async ({ page, browserName }) => {
  test.skip(browserName !== 'chromium', 'CDP virtual authenticator');
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2', transport: 'internal', hasResidentKey: true,
      hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true,
    },
  });
  try {
    const events: string[] = [];
    page.on('response', response => {
      if (response.url().endsWith('/assets/passkeys.mjs')) {
        events.push(response.status() + ' ' + response.headers()['content-type']);
      }
    });
    page.on('request', request => {
      if (request.url().endsWith('/signup/passkey/start')) events.push('start');
    });
    const username = 'resident-' + Date.now();
    await page.goto('/signup');
    await page.fill('#signup-username', username);
    await page.fill('#signup-email', username + '@example.com');
    await page.click('#passkey-signup-btn');
    await page.waitForURL('/');
    expect(events).toEqual(['200 text/javascript', 'start']);
    await page.goto('/settings/security');
    const key = page.locator('.passkey-row input[name=name]');
    const id = await key.getAttribute('id');
    expect(id).toMatch(/^passkey-name-[a-f0-9-]{36}$/);
    await page.context().clearCookies();
    await page.goto('/login');
    await page.click('#passkey-login-btn');
    await page.waitForURL('/');
    await page.goto('/settings/security');
    await expect(key).toHaveAttribute('id', id!);
  } finally {
    await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId });
  }
});

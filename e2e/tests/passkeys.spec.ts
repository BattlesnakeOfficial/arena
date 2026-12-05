// Deterministic coverage for the /login passkey ceremony arming races
// (DEV-2851 round 2): a quick click on "Sign in with passkey" must take
// over the conditional (autofill) setup, which arms after two awaits
// (mediation support, then the options request). Browsers allow exactly
// one outstanding WebAuthn request per document, so a stale setup starting
// its own credentials.get() next to the modal one is a real collision.
//
// The WebAuthn surface is stubbed from an init script: the mediation
// check resolves only when the test says so, and every credentials.get()
// call is recorded and never resolves — these tests pin the arming logic,
// not a completed sign-in. The options endpoint is routed through the real
// server with a test-controlled hold, so the page sees genuine challenges.
import { test, expect, Page } from '../fixtures/test';

interface GetCall {
  mediation?: string;
  hasSignal: boolean;
}

declare global {
  interface Window {
    __passkeyGetCalls: GetCall[];
    __resolveMediation: (available: boolean) => void;
  }
}

async function getCalls(page: Page): Promise<GetCall[]> {
  return page.evaluate(() => window.__passkeyGetCalls);
}

// Record every navigator.credentials.get call (never resolving) and make
// isConditionalMediationAvailable test-controlled. Must run before the
// page's scripts: passkeys.js reads the availability at page load.
async function stubWebAuthn(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const w = window as unknown as {
      __passkeyGetCalls: Array<{ mediation?: string; hasSignal: boolean }>;
      __resolveMediation: (available: boolean) => void;
    };
    w.__passkeyGetCalls = [];
    if (!window.PublicKeyCredential) {
      // Browsers without the WebAuthn surface would hide the passkey
      // controls; the login script only checks for its presence.
      (window as unknown as { PublicKeyCredential: unknown }).PublicKeyCredential =
        function PublicKeyCredential() {};
    }
    (window.PublicKeyCredential as unknown as {
      isConditionalMediationAvailable: () => Promise<boolean>;
    }).isConditionalMediationAvailable = () =>
      new Promise<boolean>((resolve) => {
        w.__resolveMediation = resolve;
      });
    Object.defineProperty(navigator, 'credentials', {
      configurable: true,
      value: {
        get: (options: { mediation?: string; signal?: AbortSignal }) => {
          w.__passkeyGetCalls.push({
            mediation: options?.mediation,
            hasSignal: !!options?.signal,
          });
          return new Promise<never>(() => {});
        },
      },
    });
  });
}

test.describe('Passkey login ceremony arming', () => {
  test('clicking while the page-load options request is pending takes over', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    let releaseFirst!: () => void;
    const firstHeld = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      if (optionsRequests === 1) await firstHeld; // the page-load request stays pending
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    // Conditional mediation reports available, so the page-load setup
    // fetches its options and awaits the held response.
    await page.evaluate(() => window.__resolveMediation(true));
    await expect.poll(() => optionsRequests).toBe(1);

    await page.click('#passkey-login-btn');
    // The click wins: fresh options, then exactly one credentials.get —
    // the modal one (no mediation, no abort signal).
    await expect.poll(() => getCalls(page).then((calls) => calls.length)).toBe(1);
    expect((await getCalls(page))[0]).toEqual({ mediation: undefined, hasSignal: false });

    // Release the held page-load response: the stale setup must abandon
    // (generation guard) instead of starting a conditional request.
    releaseFirst();
    await page.waitForTimeout(250); // grace for the stale setup to (wrongly) proceed

    expect(await getCalls(page)).toHaveLength(1);
    expect(optionsRequests).toBe(2); // page-load + click; the stale setup never re-fetches
  });

  test('clicking while the mediation check is pending takes over', async ({ page }) => {
    await stubWebAuthn(page);

    let optionsRequests = 0;
    await page.route('**/auth/passkey/options', async (route) => {
      optionsRequests += 1;
      const response = await route.fetch();
      await route.fulfill({ response });
    });

    await page.goto('/login');
    // The page-load setup is awaiting the stubbed mediation check, so no
    // options request has fired yet.
    expect(optionsRequests).toBe(0);

    await page.click('#passkey-login-btn');
    await expect.poll(() => getCalls(page).then((calls) => calls.length)).toBe(1);
    expect((await getCalls(page))[0]).toEqual({ mediation: undefined, hasSignal: false });
    expect(optionsRequests).toBe(1); // only the click's request

    // Now the stale mediation check resolves: the setup must abandon
    // instead of fetching options and starting a conditional request.
    await page.evaluate(() => window.__resolveMediation(true));
    await page.waitForTimeout(250); // grace for the stale setup to (wrongly) proceed

    expect(await getCalls(page)).toHaveLength(1);
    expect(optionsRequests).toBe(1);
  });
});

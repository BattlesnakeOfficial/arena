// Passkey ceremonies (DEV-2851) for the /login page and Settings > Security.
//
// webauthn-rs serializes binary fields (challenge, user.id, credential ids)
// as base64url strings; navigator.credentials.* wants ArrayBuffers. The
// resulting credential is serialized back to base64url JSON, written into a
// hidden form field, and the form is submitted as a normal navigation so the
// server's 303 / token-page responses take over.
//
// Error surfacing is load-bearing: a ceremony throw never reaches the
// server (options/start returned 200, finish is never sent), so every catch
// writes #passkey-error AND logs to the console.
(() => {
  type Json = Record<string, unknown>;

  const moduleUrl = document.querySelector<HTMLScriptElement>(
    'script[data-passkeys-module]'
  )!.dataset.passkeysModule!;
  type Client = {
    register(options: Json): Promise<Json>;
    authenticate(options: Json): Promise<Json>;
  };
  const loadClient = (): Promise<Client> => import(moduleUrl);
  function showError(e: unknown): void {
    const name = e instanceof Error ? e.name : 'Error';
    const message = e instanceof Error ? e.message : String(e);
    console.error(`passkey ceremony failed: ${name}: ${message}`, e);
    const el = document.getElementById('passkey-error');
    if (!el) return;
    if (name === 'NotAllowedError') {
      el.textContent = 'The passkey request was cancelled or timed out. Try again.';
    } else if (name === 'SignupRejected') {
      // Signup start rejections carry the server's user-facing validation
      // copy (taken/reserved username, invalid email, rate limit); render
      // it verbatim instead of the generic passkey fallback.
      el.textContent = message;
    } else {
      el.textContent = `Something went wrong with your passkey (${name}). Try again.`;
    }
  }

  function clearError(): void {
    const el = document.getElementById('passkey-error');
    if (el) el.textContent = '';
  }

  function submitCredential(form: HTMLFormElement, credential: Json): void {
    const input = form.querySelector('input[name="credential"]') as HTMLInputElement | null;
    if (!input) throw new Error('credential field missing');
    input.value = JSON.stringify(credential);
    form.submit();
  }

  async function postJson(url: string, body: Json): Promise<Json> {
    const res = await fetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
      credentials: 'same-origin',
    });
    if (!res.ok) throw new Error(`${url} returned ${res.status}`);
    return (await res.json()) as Json;
  }

  function setUpLogin(form: HTMLFormElement, btn: HTMLButtonElement): void {
    if (!window.PublicKeyCredential) {
      // No WebAuthn: hide the passkey button; GitHub remains.
      btn.hidden = true;
      return;
    }

    const optionsBody = (): Json => ({
      cli: btn.dataset.cli === 'true',
      resume: btn.dataset.resume === 'true',
    });

    // Fresh options per ceremony: the server keeps ONE challenge slot per
    // session (a new start replaces it), so every get() pairs with the
    // options request immediately before it.
    btn.addEventListener('click', async () => {
      if (btn.disabled) return;
      // One ceremony at a time: the button stays disabled until the
      // ceremony fails (a success navigates away). While one is in
      // flight, a second click can't fire a second options request,
      // which would overwrite the server's single challenge slot.
      btn.disabled = true;
      clearError();
      try {
        const client = await loadClient();
        const options = await postJson('/auth/passkey/options', optionsBody());
        submitCredential(form, await client.authenticate(options));
      } catch (e) {
        btn.disabled = false;
        showError(e);
      }
    });

    // bfcache restore: a back-forward-cached page can carry a button
    // still disabled from an abandoned ceremony.
    window.addEventListener('pageshow', (e) => {
      if (e.persisted) btn.disabled = false;
    });

    // The form has no text field now, but a stray submit (an extension, a
    // future field) must route to the button rather than POST an empty
    // credential.
    form.addEventListener('submit', (e) => {
      const input = form.querySelector('input[name="credential"]') as HTMLInputElement | null;
      if (!input || !input.value) {
        e.preventDefault();
        btn.click();
      }
    });
  }

  function setUpRegistration(form: HTMLFormElement, btn: HTMLButtonElement): void {
    if (!window.PublicKeyCredential) {
      btn.disabled = true;
      const el = document.getElementById('passkey-error');
      if (el) el.textContent = "This browser doesn't support passkeys.";
      return;
    }
    btn.addEventListener('click', async () => {
      clearError();
      try {
        // Recovery registration (DEV-2853) rides this wiring with its own
        // start URL (`data-start-url`); the Security page's default is
        // the attribute's absence.
        const startUrl: string = btn.dataset.startUrl || '/settings/security/passkeys/start';
        const client = await loadClient();
        submitCredential(form, await client.register(await postJson(startUrl, {})));
      } catch (e) {
        showError(e);
      }
    });
    // Enter in the name field would submit without a credential.
    form.addEventListener('submit', (e) => {
      const input = form.querySelector('input[name="credential"]') as HTMLInputElement | null;
      if (!input || !input.value) {
        e.preventDefault();
        btn.click();
      }
    });
  }

  // Native signup (DEV-2852): same bundle, same ceremony plumbing, but the
  // username/email ride the start request and must not change between the
  // ceremony and the submit — they're frozen (read-only) after a successful
  // create(), and unfrozen when anything fails so a typo can be fixed.
  // A start rejection throws one of these so showError renders the
  // server's validation copy verbatim (the generic Error fallback would
  // hide it). Named, not subclassed: dispatch is on `name`, which survives
  // any bundle downleveling.
  function signupRejected(message: string): Error {
    const e = new Error(message);
    e.name = 'SignupRejected';
    return e;
  }

  async function setUpSignup(form: HTMLFormElement, btn: HTMLButtonElement): Promise<void> {
    if (!window.PublicKeyCredential) {
      btn.disabled = true;
      const el = document.getElementById('passkey-error');
      if (el) el.textContent = "This browser doesn't support passkeys.";
      return;
    }
    const usernameInput = form.querySelector('input[name="username"]') as HTMLInputElement | null;
    const emailInput = form.querySelector('input[name="email"]') as HTMLInputElement | null;
    const unlockInputs = (): void => {
      if (usernameInput) usernameInput.readOnly = false;
      if (emailInput) emailInput.readOnly = false;
    };
    btn.addEventListener('click', async () => {
      if (btn.disabled) return;
      // One ceremony at a time, like the login button: the server keeps ONE
      // challenge slot per session, so a second start while one is in flight
      // would replace the first ceremony's challenge (completing that prompt
      // then fails verification) and burn a second signup-attempt record. A
      // double click must not do that. The button re-enables on failure; a
      // success submits the form and navigates away.
      btn.disabled = true;
      clearError();
      try {
        const client = await loadClient();
        const res = await fetch('/signup/passkey/start', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({
            username: usernameInput ? usernameInput.value : '',
            email: emailInput ? emailInput.value : '',
          }),
          credentials: 'same-origin',
        });
        if (!res.ok) {
          unlockInputs();
          let body: Json = {};
          try {
            body = (await res.json()) as Json;
          } catch {
            // fall through to the status message
          }
          const message =
            typeof body.error === 'string' ? body.error : `${res.status} from /signup/passkey/start`;
          throw signupRejected(message);
        }
        const ccr = (await res.json()) as Json;
        // Freeze the fields: the form submits exactly what the server-side
        // envelope holds, or the finish compares mismatch → expired.
        if (usernameInput) usernameInput.readOnly = true;
        if (emailInput) emailInput.readOnly = true;
        try {
          submitCredential(form, await client.register(ccr));
        } catch (e) {
          unlockInputs();
          throw e;
        }
      } catch (e) {
        btn.disabled = false;
        showError(e);
      }
    });
    // bfcache restore: a back-forward-cached page can carry a button still
    // disabled (and fields still frozen) from an abandoned ceremony.
    window.addEventListener('pageshow', (e) => {
      if (e.persisted) {
        btn.disabled = false;
        unlockInputs();
      }
    });
    // Enter in either field would submit without a credential.
    form.addEventListener('submit', (e) => {
      const input = form.querySelector('input[name="credential"]') as HTMLInputElement | null;
      if (!input || !input.value) {
        e.preventDefault();
        btn.click();
      }
    });
  }

  const loginForm = document.getElementById('passkey-login-form') as HTMLFormElement | null;
  const loginBtn = document.getElementById('passkey-login-btn') as HTMLButtonElement | null;
  if (loginForm && loginBtn) {
    setUpLogin(loginForm, loginBtn);
  }

  const addForm = document.getElementById('passkey-add-form') as HTMLFormElement | null;
  const addBtn = document.getElementById('passkey-add-btn') as HTMLButtonElement | null;
  if (addForm && addBtn) {
    setUpRegistration(addForm, addBtn);
  }

  const signupForm = document.getElementById('passkey-signup-form') as HTMLFormElement | null;
  const signupBtn = document.getElementById('passkey-signup-btn') as HTMLButtonElement | null;
  if (signupForm && signupBtn) {
    setUpSignup(signupForm, signupBtn).catch(showError);
  }
})();

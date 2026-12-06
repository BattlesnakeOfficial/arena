// DEV-2119: countdown for teaser-window silhouettes on the achievements
// page. Reads `data-countdown-until` (epoch SECONDS) from each
// `time.cz-coming-countdown`, replaces the server-rendered ET fallback
// with the remaining time plus the release date in the viewer's local
// timezone, and re-renders on a 60s interval.
(() => {
  const countdown = (until: number, now: number): string => {
    const remaining = Math.max(0, until - now);
    // Constructed inside render()'s try block: under a POSIX locale
    // this throws like DateTimeFormat, and the server text stays.
    const relative = new Intl.RelativeTimeFormat(undefined, { numeric: 'always' });
    if (remaining >= 86_400) {
      return relative.format(Math.floor(remaining / 86_400), 'day');
    }
    if (remaining >= 3_600) {
      return relative.format(Math.floor(remaining / 3_600), 'hour');
    }
    return relative.format(Math.max(1, Math.ceil(remaining / 60)), 'minute');
  };

  const render = (el: HTMLElement, until: number, now: number): void => {
    // Intl throws RangeError under a POSIX locale (LANG=C.UTF-8 reports
    // en-US@POSIX); leave the server-rendered ET fallback in place then.
    try {
      const date = new Intl.DateTimeFormat(undefined, {
        weekday: 'short',
        month: 'short',
        day: 'numeric',
        hour: 'numeric',
      }).format(new Date(until * 1000));
      el.textContent = `Unlocks ${date} · ${countdown(until, now)}`;
    } catch (_) {
      /* keep the server-rendered fallback */
    }
  };

  const elements = Array.from(
    document.querySelectorAll<HTMLElement>('time.cz-coming-countdown[data-countdown-until]'),
  );
  if (elements.length === 0) return;

  const targets = elements.map((el) => {
    const until = Number.parseInt(el.dataset.countdownUntil ?? '', 10);
    return { el, until: Number.isInteger(until) ? until : NaN };
  });

  const tick = (): void => {
    const now = Date.now() / 1000;
    for (const { el, until } of targets) {
      if (!Number.isInteger(until)) continue;
      // When release passes mid-view, stop updating and leave the local
      // date — do not swap to "Unlocked!".
      if (until < now - 60) continue;
      render(el, until, now);
    }
  };

  tick();
  const timer = window.setInterval(() => {
    // Stop once the elements are gone (page replaced without bfcache).
    if (!document.body.contains(targets[0].el)) {
      clearInterval(timer);
      return;
    }
    tick();
  }, 60_000);
})();

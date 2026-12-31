// Rewrites server-rendered UTC timestamps into the viewer's timezone.
// Contract (components/local_time.rs): an element carrying
// data-local-time="<RFC 3339 instant>" and data-local-style one of
// datetime | short | split | date. Its fallback text is labelled UTC; we replace
// it with the same shape in local time and keep the UTC value as the
// hover title. Formatting is done by hand so a broken or POSIX locale
// (where Intl throws) can't blank the page's dates.

const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

const pad = (n: number): string => String(n).padStart(2, '0');

const clock = (d: Date): string => `${pad(d.getHours())}:${pad(d.getMinutes())}`;
const monthDay = (d: Date): string => `${MONTHS[d.getMonth()]} ${d.getDate()}`;

const localize = (el: Element): void => {
  const iso = el.getAttribute('data-local-time');
  if (!iso) return;
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return;
  const style = el.getAttribute('data-local-style');
  if (style === 'datetime') {
    // Only the leading timestamp is replaced: latency chart tooltips are SVG
    // <title>s, which can't nest a <time>, so their stats follow it as text.
    const local = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${clock(d)}`;
    el.textContent = (el.textContent ?? '').replace(/^\d{4}-\d{2}-\d{2} \d{2}:\d{2} UTC/, local);
  } else if (style === 'short') {
    el.textContent = `${monthDay(d)} ${clock(d)}`;
  } else if (style === 'date') {
    el.textContent = monthDay(d);
  } else if (style === 'split') {
    const sub = document.createElement('span');
    sub.className = 'sub';
    sub.textContent = clock(d);
    el.replaceChildren(document.createTextNode(monthDay(d)), sub);
  } else {
    return;
  }
  el.setAttribute('data-local-time-done', '');
};

const localizeAll = (): void => {
  document.querySelectorAll('[data-local-time]:not([data-local-time-done])').forEach(localize);
};

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', localizeAll, { once: true });
} else {
  localizeAll();
}

// game-status.ts swaps in fresh server HTML (UTC again) when a game ends.
document.addEventListener('arena:content-replaced', localizeAll);

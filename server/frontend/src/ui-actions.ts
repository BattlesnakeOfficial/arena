document.addEventListener('click', (event) => {
  const target = event.target instanceof Element ? event.target : null;
  const confirmed = target?.closest<HTMLElement>('[data-confirm]');
  if (confirmed && !window.confirm(confirmed.dataset.confirm ?? '')) {
    event.preventDefault();
    return;
  }
  if (target?.closest('[data-manual-refresh]')) {
    event.preventDefault();
    window.location.reload();
  }
  const secretToggle = target?.closest<HTMLElement>('[data-secret-url-toggle]');
  if (secretToggle) {
    event.preventDefault();
    event.stopPropagation();
    revealSecretUrl(secretToggle);
  }
});

document.addEventListener('keydown', (event) => {
  if (event.key !== 'Enter' && event.key !== ' ') return;
  const target = event.target instanceof Element ? event.target : null;
  const secretToggle = target?.closest<HTMLElement>('[data-secret-url-toggle]');
  if (!secretToggle || secretToggle.tagName === 'BUTTON') return;
  event.preventDefault();
  revealSecretUrl(secretToggle);
});

function revealSecretUrl(toggle: HTMLElement): void {
  const value = toggle.parentElement?.querySelector<HTMLElement>('[data-secret-url-value]');
  if (!value) return;
  toggle.hidden = true;
  value.hidden = false;
}

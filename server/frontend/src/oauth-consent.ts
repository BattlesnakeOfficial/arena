(() => {
  const group = document.getElementById('oauth-snake-access');
  if (!group) return;
  const all = group.querySelector<HTMLInputElement>('input[name="snake_access"][value="all"]');
  const selected = group.querySelector<HTMLInputElement>('input[name="snake_access"][value="selected"]');
  const status = group.querySelector('[role="status"]');
  if (!all || !selected || !status) return;

  const picks = group.querySelectorAll<HTMLInputElement>('input[name="snake_ids"]');
  picks.forEach((pick) => {
    pick.addEventListener('change', () => {
      if (!pick.checked || selected.checked) return;
      selected.checked = true;
      status.textContent = 'Only the snakes I pick selected.';
    });
  });
  // The radio announces itself; drop any message about an earlier choice.
  selected.addEventListener('change', () => {
    if (selected.checked) status.textContent = '';
  });
  all.addEventListener('change', () => {
    if (!all.checked) return;
    picks.forEach((pick) => { pick.checked = false; });
    status.textContent = 'All of my snakes selected. Individual picks cleared.';
  });
})();

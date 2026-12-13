// API tokens form: the snake picker only matters for per-snake permissions,
// so hide it until one is checked. Disabling the hidden fieldset drops its
// fields from the submit, and the server then defaults to all snakes.
(() => {
  const fieldset = document.getElementById('snake-access') as HTMLFieldSetElement | null;
  if (!fieldset) return;
  const boxes = Array.from(
    document.querySelectorAll<HTMLInputElement>('input[data-per-snake]'),
  );
  const sync = () => {
    const needed = boxes.some((box) => box.checked);
    fieldset.hidden = !needed;
    fieldset.disabled = !needed;
  };
  boxes.forEach((box) => box.addEventListener('change', sync));
  sync();
})();

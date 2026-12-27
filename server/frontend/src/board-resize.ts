const BOARD_ORIGIN = 'https://board.battlesnake.com';
const MIN_VIEWER_HEIGHT = 120;

window.addEventListener('message', (event: MessageEvent) => {
  if (event.origin !== BOARD_ORIGIN) return;
  const evt = event.data as { event?: unknown; data?: unknown } | null;
  if (evt?.event !== 'RESIZE') return;
  const payload = evt.data as { width?: unknown; height?: unknown } | null | undefined;
  const width = payload?.width;
  const height = payload?.height;
  // The board reports a transient 60px loading height during route changes.
  if (
    typeof width !== 'number' ||
    typeof height !== 'number' ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    width <= 0 ||
    height < MIN_VIEWER_HEIGHT
  ) {
    return;
  }
  (document.getElementById('board-viewer-container') as HTMLElement | null)?.style
    .setProperty('aspect-ratio', `${width} / ${height}`);
});

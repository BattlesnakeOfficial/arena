// DEV-3072: hover readout for the entry page's Rating Trajectory chart.
// Contract (routes/leaderboard.rs, trajectory_data_json): the page embeds
// `<script type="application/json" id="rating-trajectory-data">` next to the
// svg with `{windowDays, xs, points}` — `xs[i]` is the viewBox x of plotted
// game i (the same x the polylines draw), `points[i]` is
// [unix_seconds, smoothed, live]. With JS disabled nothing here runs and the
// SSR chart stands alone.

type TrajectoryData = {
  windowDays: number;
  xs: number[];
  points: Array<[unixSeconds: number, smoothed: number, live: number]>;
};

const isTrajectoryData = (v: unknown): v is TrajectoryData => {
  if (typeof v !== 'object' || v === null) return false;
  const d = v as Record<string, unknown>;
  return (
    typeof d.windowDays === 'number' &&
    Array.isArray(d.xs) &&
    d.xs.every((x) => typeof x === 'number') &&
    Array.isArray(d.points) &&
    d.xs.length === d.points.length &&
    d.points.every(
      (p) =>
        Array.isArray(p) &&
        p.length === 3 &&
        p.every((n) => typeof n === 'number'),
    )
  );
};

(() => {
  const block = document.getElementById('rating-trajectory-data');
  if (!block) return;
  const container = block.parentElement;
  if (!container) return;
  const svg = container.querySelector<SVGGraphicsElement>('svg.rating-chart');
  if (!svg) return;

  let data: TrajectoryData;
  try {
    const parsed: unknown = JSON.parse(block.textContent ?? '[]');
    if (!isTrajectoryData(parsed)) return;
    data = parsed;
  } catch (_) {
    return;
  }
  const { xs, points } = data;

  const markers = new Map<number, { x: number; title: string }>();
  svg.querySelectorAll<SVGGElement>('g.version-marker').forEach((group) => {
    const index = Number(group.dataset.index);
    const x = group.querySelector('line')?.x1.baseVal.value;
    const title = group.querySelector('title')?.textContent;
    if (Number.isInteger(index) && index >= 0 && index < points.length &&
        x !== undefined && Number.isFinite(x) && title) {
      markers.set(index, { x, title });
    }
  });

  // Index of the last game show() filled; -1 means nothing shown yet.
  let shownIndex = -1;

  // Guide line at the nearest plotted game. A vertical SVG <line> has a
  // zero-width geometry box, so visibility is toggled through `display`
  // (Playwright/e2e asserts exactly that).
  const crosshair = document.createElementNS('http://www.w3.org/2000/svg', 'line');
  crosshair.setAttribute('class', 'crosshair');
  crosshair.setAttribute('y1', '10');
  crosshair.setAttribute('y2', '210');
  crosshair.style.display = 'none';
  // Last child so it draws over the polylines; pointer-events: none keeps
  // its 1px stroke from ever being an event target.
  svg.appendChild(crosshair);

  // Tooltip with the legend's own label terms; the swatches reuse the
  // legend's recipe so each row maps onto its line. Text nodes are created
  // once and updated in place — replacing row.textContent would drop the
  // swatch span.
  const tip = document.createElement('div');
  tip.className = 'trajectory-tip';
  tip.hidden = true;
  const tipTime = document.createElement('div');
  tipTime.className = 'tip-time';
  const smoothedRow = document.createElement('div');
  smoothedRow.className = 'tip-row';
  const smoothedSwatch = document.createElement('span');
  smoothedSwatch.className = 'tip-swatch';
  const smoothedText = document.createTextNode('');
  smoothedRow.append(smoothedSwatch, smoothedText);
  const liveRow = document.createElement('div');
  liveRow.className = 'tip-row';
  const liveSwatch = document.createElement('span');
  liveSwatch.className = 'tip-swatch raw';
  const liveText = document.createTextNode('');
  liveRow.append(liveSwatch, liveText);
  const version = document.createElement('div');
  version.className = 'tip-version';
  version.hidden = true;
  tip.append(tipTime, smoothedRow, liveRow, version);
  container.appendChild(tip);

  // One formatter, built once. Intl throws RangeError under a POSIX locale
  // (LANG=C reports en-US@POSIX); degrade to a fixed UTC string instead of
  // killing the crosshair.
  const fmt: (d: Date) => string = (() => {
    try {
      const f = new Intl.DateTimeFormat(undefined, {
        month: 'short',
        day: 'numeric',
        hour: 'numeric',
        minute: '2-digit',
      });
      return (d: Date) => f.format(d);
    } catch (_) {
      return (d: Date) => `${d.toISOString().slice(0, 16).replace('T', ' ')} UTC`;
    }
  })();

  const show = (i: number, e: PointerEvent): void => {
    // Content and crosshair writes are keyed to the snapped game; the
    // tooltip position always follows the pointer. Skipping them when the
    // same game is re-shown is the cheap no-op write guard the PR review
    // suggested (fill runs again after a hide, when tip.hidden is set).
    if (i !== shownIndex || tip.hidden) {
      shownIndex = i;
      const [ts, smoothed, live] = points[i];
      tipTime.textContent = fmt(new Date(ts * 1000));
      smoothedText.textContent = `${data.windowDays}-day average ${smoothed.toFixed(2)}`;
      liveText.textContent = `Live rating ${live.toFixed(2)}`;
      const marker = markers.get(i);
      version.textContent = marker?.title ?? '';
      version.hidden = !marker;
      const x = String(xs[i]);
      crosshair.setAttribute('x1', x);
      crosshair.setAttribute('x2', x);
      crosshair.style.display = '';
    }
    // Unhide before measuring: offsetWidth is 0 while hidden, and the
    // right-edge flip depends on a real width (a sticky touch tap only
    // shows once).
    tip.hidden = false;
    const w = tip.offsetWidth;
    const h = tip.offsetHeight;
    const crect = container.getBoundingClientRect();
    const px = e.clientX - crect.left;
    const py = e.clientY - crect.top;
    let left: number;
    let top: number;
    if (px + 12 + w <= crect.width) {
      // Beside the pointer, 12px to its right.
      left = px + 12;
      top = Math.max(4, py - 16);
    } else if (px - 12 - w >= 0) {
      // Flipped to 12px left of the pointer.
      left = px - 12 - w;
      top = Math.max(4, py - 16);
    } else {
      // Narrow screens: the tooltip fits on neither side of the pointer
      // (at 375px that is a mid-chart band roughly x 141-194), so center
      // it on the pointer and step vertically clear of it — clamping to
      // left = 0 instead would drop the box on top of the pointer and the
      // crosshair it is reading.
      left = Math.min(Math.max(0, px - w / 2), Math.max(0, crect.width - w));
      const above = py - h - 16;
      // A wrapped version can be taller than the phone plot. Let it
      // extend above the chart when visible, keeping the legend clear.
      if (above >= 0 || (!version.hidden && crect.top + above >= 4)) {
        top = above;
      } else {
        top = py + 32;
        // Keep the box inside the container when the pointer leaves room
        // for it — the pointer stays outside the box either way.
        if (top + h > crect.height && py < crect.height - h) {
          top = crect.height - h;
        }
      }
    }
    tip.style.left = `${left}px`;
    tip.style.top = `${top}px`;
  };

  const hide = (): void => {
    tip.hidden = true;
    crosshair.style.display = 'none';
  };

  // Nearest plotted game in viewBox x; ties resolve to the lowest index.
  const nearest = (vbX: number): number => {
    let best = 0;
    let bestDist = Infinity;
    for (let i = 0; i < xs.length; i++) {
      const dist = Math.abs(vbX - xs[i]);
      if (dist < bestDist) {
        bestDist = dist;
        best = i;
      }
    }
    return best;
  };

  const onPoint = (e: PointerEvent): void => {
    const ctm = svg.getScreenCTM();
    if (!ctm) return;
    const { x, y } = new DOMPoint(e.clientX, e.clientY).matrixTransform(ctm.inverse());
    let index = nearest(x);
    if (y >= 10 && y <= 210) {
      // Reserve the larger tap target for the bottom strip so games in
      // dense clusters can still be inspected higher up the plot.
      const strip = (210 - y) * Math.hypot(ctm.c, ctm.d) <= 24;
      const hover = e.pointerType === 'mouse' || e.pointerType === 'pen';
      let radius = strip ? 14 : hover ? 2 : -1;
      const scale = Math.hypot(ctm.a, ctm.b);
      markers.forEach((marker, i) => {
        const distance = Math.abs(marker.x - x) * scale;
        // DOM order is chronological, so the newer marker wins ties.
        if (distance <= radius) {
          radius = distance;
          index = i;
        }
      });
    }
    show(index, e);
  };

  svg.addEventListener('pointermove', onPoint, { passive: true });
  svg.addEventListener('pointerdown', onPoint, { passive: true });
  // The implicit touch pointerleave after pointerup must not kill the
  // sticky tooltip; pointercancel (the vertical-scroll path) always hides.
  svg.addEventListener(
    'pointerleave',
    (e: PointerEvent) => {
      if (e.pointerType === 'mouse' || e.pointerType === 'pen') hide();
    },
    { passive: true },
  );
  svg.addEventListener('pointercancel', () => hide(), { passive: true });
  // Dismiss the sticky touch tooltip with any pointerdown outside the chart.
  document.addEventListener(
    'pointerdown',
    (e: PointerEvent) => {
      if (!(e.target instanceof Node) || !container.contains(e.target)) hide();
    },
    { passive: true },
  );
})();

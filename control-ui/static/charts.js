const observedCanvases = new WeakMap();
const observer = new ResizeObserver(entries => {
  for (const {target} of entries) observedCanvases.get(target)?.();
});

const shortHour = new Intl.DateTimeFormat(undefined, {hour: 'numeric'});
const mediumTime = new Intl.DateTimeFormat(undefined, {hour: 'numeric', minute: '2-digit'});
const MONO = '11px ui-monospace, Menlo, monospace';

function canvasContext(canvas) {
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  if (!width || !height) return null;
  const ratio = Math.min(window.devicePixelRatio || 1, 3);
  canvas.width = Math.round(width * ratio);
  canvas.height = Math.round(height * ratio);
  const ctx = canvas.getContext('2d');
  ctx.scale(ratio, ratio);
  ctx.font = MONO;
  return {ctx, width, height};
}

function observe(canvas, draw) {
  observedCanvases.set(canvas, draw);
  observer.observe(canvas);
  draw();
}

export function stopObserving(canvas) {
  observer.unobserve(canvas);
  observedCanvases.delete(canvas);
}

function colour(canvas, name) {
  return getComputedStyle(canvas).getPropertyValue(name).trim();
}

export function drawJobChart(canvas, buckets, day) {
  const peak = Math.max(...buckets.map(bucket => bucket.succeeded + bucket.failed + bucket.interrupted + bucket.cancelled), 2);
  const top = Math.ceil(peak / 2) * 2;
  const timeSpan = day.to - day.from;
  observe(canvas, () => {
    const result = canvasContext(canvas);
    if (!result) return;
    const {ctx, width, height} = result;
    const left = ctx.measureText(String(top)).width + 10;
    const right = width - 5;
    const baseline = height - 21;
    const plotHeight = baseline - 10;
    const x = time => left + (time - day.from) * (right - left) / timeSpan;
    const y = value => baseline - value * plotHeight / top;
    const muted = colour(canvas, '--muted');
    ctx.strokeStyle = colour(canvas, '--line');
    ctx.fillStyle = muted;
    for (const count of [0, top / 2, top]) {
      const row = y(count);
      ctx.beginPath();
      ctx.moveTo(left, row);
      ctx.lineTo(right, row);
      ctx.stroke();
      ctx.fillText(String(count), 0, row + 4);
    }
    const labelDate = new Date(day.from);
    for (const hour of [0, 6, 12, 18]) {
      labelDate.setHours(hour, 0, 0, 0);
      const label = shortHour.format(labelDate);
      const labelX = Math.min(x(labelDate.getTime()), right - ctx.measureText(label).width);
      ctx.fillText(label, labelX, height - 5);
    }
    const hourWidth = (right - left) * 3600_000 / timeSpan;
    const segments = [
      [bucket => bucket.succeeded, colour(canvas, '--blue')],
      [bucket => bucket.failed + bucket.interrupted, colour(canvas, '--alert')],
      [bucket => bucket.cancelled, muted],
    ];
    for (const bucket of buckets) {
      const barX = x(bucket.start_ms) + hourWidth * .12;
      const barStart = Math.max(left, barX);
      const barEnd = Math.min(right, barX + hourWidth * .76);
      if (barEnd <= barStart) continue;
      let offset = 0;
      for (const [valueOf, fill] of segments) {
        const value = valueOf(bucket);
        ctx.fillStyle = fill;
        ctx.fillRect(barStart, y(offset + value), barEnd - barStart, y(offset) - y(offset + value));
        offset += value;
      }
    }
  });
}

export function drawMetricChart(canvas, points, day, maxGap) {
  observe(canvas, () => {
    const result = canvasContext(canvas);
    if (!result) return;
    const {ctx, width, height} = result;
    const bottom = height - 17;
    const x = time => 2 + (time - day.from) * (width - 4) / (day.to - day.from);
    const y = value => 2 + (100 - value) * (bottom - 4) / 100;
    ctx.strokeStyle = colour(canvas, '--line');
    for (const level of [0, 50, 100]) {
      ctx.beginPath();
      ctx.moveTo(0, y(level));
      ctx.lineTo(width, y(level));
      ctx.stroke();
    }
    ctx.fillStyle = colour(canvas, '--muted');
    ctx.fillText(mediumTime.format(day.from), 0, height - 2);
    const lastLabel = mediumTime.format(day.to);
    ctx.fillText(lastLabel, width - ctx.measureText(lastLabel).width, height - 2);
    ctx.strokeStyle = colour(canvas, '--blue');
    ctx.lineWidth = 1.5;
    ctx.beginPath();
    let previous = null;
    for (const point of points) {
      const position = [x(point.at_ms), y(point.value)];
      if (previous === null || point.at_ms - previous > maxGap) {
        ctx.moveTo(...position);
        ctx.lineTo(position[0] + 1, position[1]);
      } else {
        ctx.lineTo(...position);
      }
      previous = point.at_ms;
    }
    ctx.stroke();
  });
}

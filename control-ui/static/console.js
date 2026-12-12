import {breakdown, bytes, cacheStats, connectionParts, duration, mean, phases, recentJobs, replayStatus} from './jobs.js';
import {drawJobChart, drawMetricChart, stopObserving} from './charts.js';
import {
  awsCost, capacity, controllerModels, currentReading, currentWorkerRate, int,
  jobOutcomes, knownSum, localDay, readingWindow, records, selectedControllers, workerModels, workerStatus,
} from './observations.js';

const byId = id => document.getElementById(id);
const navLinks = [...document.querySelectorAll('[data-page]')];
const sections = [...document.querySelectorAll('[data-view]')];
const titles = {overview: 'Fleet overview', workers: 'Workers', jobs: 'Jobs'};
const decimal = new Intl.NumberFormat(undefined, {maximumFractionDigits: 1});
const percent = new Intl.NumberFormat(undefined, {style: 'percent', minimumFractionDigits: 0, maximumFractionDigits: 1});
const dollars = new Intl.NumberFormat(undefined, {style: 'currency', currency: 'USD', maximumFractionDigits: 2});
const hourlyDollars = new Intl.NumberFormat(undefined, {style: 'currency', currency: 'USD', maximumFractionDigits: 4});
const time = new Intl.DateTimeFormat(undefined, {hour: 'numeric', minute: '2-digit', timeZoneName: 'short'});
const date = new Intl.DateTimeFormat(undefined, {weekday: 'long', month: 'long', day: 'numeric'});
const jobDate = new Intl.DateTimeFormat(undefined, {
  month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit', second: '2-digit',
});
const timeOfDay = new Intl.DateTimeFormat(undefined, {hour: 'numeric', minute: '2-digit'});
const states = {
  standby: 'Standby', check_stale: 'Check stale', check_failed: 'Check failed',
  connecting: 'Connecting', live: 'Live', stale: 'Stale', unavailable: 'Unavailable', unknown: 'Unknown',
  ready: 'Ready', busy: 'Busy', idle: 'Idle', running: 'Running', starting: 'Starting', stopping: 'Stopping',
  stopped: 'Stopped', draining: 'Draining', retiring: 'Retiring', paused: 'Paused', offline: 'Offline',
  queued: 'Queued', scheduling: 'Scheduling', cancelling: 'Canceling', cancelled: 'Canceled',
  succeeded: 'Succeeded', failed: 'Failed', interrupted: 'Interrupted',
};

const view = {
  controllers: [], controllerIndex: null, workerKey: null, jobKey: null, operation: '', cursors: new Map(), page: 'overview',
  day: localDay(), loading: true, refreshing: false, requestFailed: false, timer: undefined,
};

function waitingForSnapshot(controller) {
  return controller.refreshing === true && !controller.snapshot;
}

function controllerState(controller) {
  return waitingForSnapshot(controller) ? 'connecting' : controller.status;
}

function node(tag, className, ...children) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  element.append(...children.filter(child => child != null));
  return element;
}

function label(id, text) {
  byId(id).textContent = text;
}

function numberLabel(id, value, formatted = value === null ? '—' : decimal.format(value)) {
  const element = byId(id);
  element.textContent = formatted;
  element.title = value === null ? 'Unavailable' : '';
}

function statusTag(state) {
  const value = Object.hasOwn(states, state) ? state : 'unknown';
  return node('span', `state-tag ${value}`, states[value]);
}

function age(at, now = Date.now()) {
  if (int(at) === null || at > now + 60_000) return null;
  const seconds = Math.max(0, Math.floor((now - at) / 1000));
  return seconds < 10 ? 'just now' : `${span(seconds * 1000)} ago`;
}

function span(value) {
  if (int(value) === null) return '—';
  if (value < 60_000) return `${Math.floor(value / 1000)}s`;
  if (value < 3600_000) return `${Math.floor(value / 60_000)}m`;
  const hours = Math.floor(value / 3600_000);
  const minutes = Math.floor(value / 60_000) % 60;
  return minutes ? `${hours}h ${minutes}m` : `${hours}h`;
}

function provenance(controller) {
  const moment = int(controller.observed_at_ms) ?? int(controller.snapshot?.observed_at_ms);
  const observed = age(moment);
  const version = controller.snapshot?.controller_version;
  return [version && `v${String(version).replace(/^v/, '')}`, observed && `Seen ${observed}`].filter(Boolean).join(' · ');
}

function renderScope() {
  const select = byId('controller-scope');
  const options = [['', 'All controllers'], ...view.controllers.map(controller => [String(controller.index), controller.label])];
  const matches = select.options.length === options.length && options.every(([value, description], i) => {
    return select.options[i].value === value && select.options[i].text === description;
  });
  if (!matches) select.replaceChildren(...options.map(([value, description]) => new Option(description, value)));
  if (view.controllerIndex !== null && !view.controllers.some(controller => controller.index === view.controllerIndex)) view.controllerIndex = null;
  select.value = view.controllerIndex === null ? '' : String(view.controllerIndex);
}

function renderCoverage(selection) {
  const coverage = byId('coverage');
  let message = '';
  if (view.requestFailed) message = 'Dashboard connection unavailable. Showing the last response where available.';
  else if (selection.coverage === 'partial') message = 'Partial coverage. Totals include only reachable controllers and count each controller once.';
  else if (selection.coverage === 'last known') message = 'Controllers are unreachable. Figures show the last observations.';
  else if (!view.loading && selection.coverage === 'unavailable' && !selection.eligible.some(waitingForSnapshot)) message = 'No controller observations are available.';
  coverage.hidden = !message;
  coverage.textContent = message;
}

function appendLeaseRow(controller, data) {
  const last = controller.status === 'live' ? '' : ' · last known';
  const queued = int(controller.snapshot?.queue?.queued);
  const active = int(controller.snapshot?.queue?.running);
  const scheduling = int(controller.snapshot?.queue?.scheduling);
  const cancelling = int(controller.snapshot?.queue?.cancelling);
  const oldest = int(controller.snapshot?.queue?.oldest_wait_ms);
  const stateText = [active !== null && `${active} running`, queued > 0 && `${queued} queued`, scheduling > 0 && `${scheduling} scheduling`,
    cancelling > 0 && `${cancelling} canceling`, oldest > 0 && `oldest ${span(oldest)}`].filter(Boolean).join(' · ');
  const name = node('div', 'lease-name', node('strong', '', controller.label), stateText ? node('small', '', stateText) : null);
  const current = data.upSlots === null ? '' : ` · ${data.upSlots} slots on up workers`;
  const description = data.leased === null ? `Slot use unavailable${last}` : `${data.leased} leased${current}${last}`;
  const used = node('span', 'mono', description);
  if (data.leasedUp === null || data.upSlots === null || data.upSlots === 0 || data.leasedUp > data.upSlots) return node('div', 'lease-item', name, node('span'), used);
  const bar = node('progress');
  bar.max = data.upSlots;
  bar.value = data.leasedUp;
  bar.setAttribute('aria-label', `${controller.label} leased slots on up workers`);
  return node('div', 'lease-item', name, bar, used);
}

function renderCapacity(selection) {
  const rows = selection.included.map(controller => [controller, capacity(controller)]);
  const up = knownSum(rows.map(([, data]) => data.up));
  const leaseFree = knownSum(rows.map(([, data]) => data.leaseFree));
  const upSlots = knownSum(rows.map(([, data]) => data.upSlots));
  const taken = knownSum(rows.map(([, data]) => data.leased));
  const queued = knownSum(selection.included.map(controller => int(controller.snapshot.queue?.queued)));
  const running = knownSum(selection.included.map(controller => int(controller.snapshot.queue?.running)));
  const counts = rows.map(([, data]) => data);
  const unknown = counts.some(data => data.unknown > 0);
  const start = counts.reduce((sum, data) => sum + data.starting, 0);
  numberLabel('up-workers', up, up === null ? '—' : `${up}${unknown ? '+' : ''}`);
  numberLabel('leased-slots', taken);
  label('slot-caption', `Leased slots${upSlots === null ? '' : ` · ${upSlots} on up workers`}`);
  numberLabel('queued-jobs', queued);
  const leaseFreePartial = counts.some(data => data.leaseFreePartial);
  const leaseFreeLabel = leaseFree === null ? '' : `${leaseFree}${leaseFreePartial ? '+' : ''} lease-free`;
  label('worker-state-caption', ['Workers up', leaseFreeLabel, start > 0 && `${start} starting`, unknown && 'some unknown'].filter(Boolean).join(' · '));
  byId('fleet-availability-note').hidden = leaseFree === null || counts.every(data => data.knownReadiness);
  label('queue-caption', running === null ? 'Queued jobs' : `Queued · ${running} running`);
  byId('fleet-by-controller').replaceChildren(...(rows.length ? rows.map(([controller, data]) => appendLeaseRow(controller, data))
    : [node('p', 'empty', view.loading || selection.eligible.some(waitingForSnapshot) ? 'Waiting for controllers.' : 'Capacity is unavailable.')]));
}

function formatUsd(microDollars, hourly = false) {
  if (microDollars === null) return '—';
  const price = microDollars / 1e6;
  if (price > 0 && price < (hourly ? .0001 : .01)) return hourly ? '<$0.0001' : '<$0.01';
  return (hourly ? hourlyDollars : dollars).format(price);
}

function renderSpending(selection) {
  const estimates = awsCost(selection.included, view.day);
  const projection = selection.coverage === 'live' ? estimates.projected : null;
  const partial = estimates.partial || selection.coverage !== 'live';
  numberLabel('rate', estimates.rate, formatUsd(estimates.rate, true));
  numberLabel('day-cost', estimates.accrued, formatUsd(estimates.accrued));
  numberLabel('projected-cost', projection, formatUsd(projection));
  label('spend-rate-caption', selection.coverage === 'last known' ? 'per hour last seen' : 'per hour now');
  label('day-cost-caption', partial && estimates.accrued !== null ? 'Today · known subtotal' : 'Today so far');
  label('projected-cost-caption', partial && projection !== null ? 'By midnight · known only' : 'By midnight');
  let message = 'No priced EC2 observations for this view.';
  if (estimates.rate !== null || estimates.accrued !== null) {
    message = partial
      ? 'Known subtotal. Some rates, usage, or controllers are unavailable.'
      : 'Projection assumes the current rate holds. Compute charges only.';
  }
  label('spend-note', message);
}

function renderControllers(selection) {
  const focused = document.activeElement?.dataset.controller;
  const online = selection.eligible.filter(controller => controller.status === 'live').length;
  label('controller-coverage', selection.eligible.length ? `${online} of ${selection.eligible.length} live` : '');
  const rows = selection.eligible.map(controller => {
    const details = waitingForSnapshot(controller) ? 'Waiting for first observation' : controller.error || provenance(controller) || 'Waiting for observation';
    const body = node('span', '', node('strong', '', controller.label), node('small', 'small-label', details),
      controller.telemetry_error && controller.status === 'live' ? node('small', 'small-label', 'Telemetry unavailable') : null);
    const button = node('button', 'controller-row', body, statusTag(controllerState(controller)));
    button.type = 'button';
    button.dataset.controller = String(controller.index);
    button.addEventListener('click', () => {
      view.controllerIndex = controller.index;
      render();
      byId('controller-scope').focus();
    });
    return node('li', '', button);
  });
  byId('controller-list').replaceChildren(...(rows.length ? rows : [node('li', 'empty', view.loading ? 'Connecting…' : 'No controllers returned.')]));
  if (focused) [...byId('controller-list').querySelectorAll('.controller-row')]
    .find(button => button.dataset.controller === focused)?.focus({preventScroll: true});
}

function summaryItem(quantity, wording) {
  return node('span', 'summary-item', node('strong', '', quantity), ` ${wording}`);
}

function renderJobSummary(prefix, selection, outcomes) {
  const stats = byId(`${prefix === 'overview' ? 'overview-job' : 'jobs'}-summary`);
  const chart = byId(`${prefix}-chart`);
  const empty = byId(`${prefix}-chart-empty`);
  chart.hidden = !outcomes || outcomes.buckets.length === 0;
  empty.hidden = !chart.hidden;
  if (chart.hidden) {
    stopObserving(chart);
    empty.textContent = outcomes ? 'No jobs completed in this window.' : 'Job history is unavailable for this window.';
  } else {
    drawJobChart(chart, outcomes.buckets, view.day);
  }
  if (!outcomes) {
    stats.replaceChildren();
    return;
  }
  const rate = outcomes.successRate === null ? '—' : percent.format(outcomes.successRate);
  const active = knownSum(selection.included.map(controller => int(controller.snapshot?.queue?.running)));
  stats.replaceChildren(
    summaryItem(decimal.format(outcomes.completed), 'finished'),
    summaryItem(rate, 'succeeded'),
    active === null ? '' : summaryItem(decimal.format(active), 'running now'),
    outcomes.partial ? node('span', 'small-label', 'Partial history') : '',
  );
}

function dataTable(columns, values) {
  const head = node('thead', '', node('tr', '', ...columns.map(column => {
    const cell = node('th', '', column);
    cell.scope = 'col';
    return cell;
  })));
  const body = node('tbody', '', ...values.map(([title, ...rest]) => {
    const header = node('th', '', title);
    header.scope = 'row';
    return node('tr', '', header, ...rest.map(value => node('td', 'mono', value)));
  }));
  const wrapper = node('div', 'table-scroll', node('table', 'data-table', head, body));
  return wrapper;
}

function banner(tag, headline, subtitle, link = null) {
  label('pool-tag', tag);
  label('pool-head', headline);
  label('pool-sub', subtitle);
  const action = byId('pool-link');
  action.hidden = !link;
  if (link) {
    action.href = link[0];
    action.textContent = link[1];
  }
}

function slotMeter(worker) {
  const {slots, leased} = worker;
  const text = leased === null ? '—' : slots === null ? String(leased) : `${leased} / ${slots}`;
  const meter = node('span', 'slots');
  if (slots && leased !== null && slots <= 16) {
    for (let i = 0; i < slots; i++) meter.append(node('i', i < leased ? 'leased' : ''));
  }
  return node('span', 'slot-count', meter, text);
}

function slotSummary(controllers) {
  const running = knownSum(controllers.map(c => capacity(c).upSlots));
  const onDemand = knownSum(controllers.flatMap(workerModels)
    .filter(w => w.state === 'base_present').map(w => w.slots));
  return [`${running ?? '—'} slots on up workers`, onDemand && `${onDemand} macOS slots on demand`].filter(Boolean).join(' · ');
}

function renderPool(selection) {
  const count = field => knownSum(selection.included.map(c => int(c.snapshot.queue?.[field])));
  const running = count('running');
  const queued = count('queued');
  const workers = selection.included.flatMap(workerModels).filter(w => w.present)
    .sort((a, b) => b.leased - a.leased || a.name.localeCompare(b.name));
  const rate = formatUsd(awsCost(selection.included, view.day).rate, true);
  const busy = running === null ? 'Waiting for data' : running === 0 ? 'Pool at rest' :
    `${running} ${running === 1 ? 'job' : 'jobs'} in the pool`;
  const scheduling = count('scheduling');
  banner('Build activity', busy, [`${queued ?? '—'} queued`, scheduling && `${scheduling} scheduling`,
    slotSummary(selection.included), rate !== '—' && `EC2 est. ${rate}/hr`].filter(Boolean).join(' · '),
    ['#jobs', 'Explore jobs →']);
  const preview = workers.slice(0, 4).map(worker => workerRow(worker, true));
  byId('worker-preview').replaceChildren(...(preview.length ? preview : [node('p', 'empty', 'No workers reported.')]));
  const waiting = recentJobs(selection.included, view.day).filter(r => ['queued', 'scheduling'].includes(r.job.status));
  const rows = waiting.slice(0, 4).map(r => {
    const button = node('button', 'queue-row', node('span', '', node('strong', '', jobName(r)),
      node('small', '', r.controller.label)), statusTag(r.job.status), duration(r.elapsed));
    button.onclick = () => {
      view.cursors.clear();
      view.jobKey = r.key;
      view.operation = '';
      location.hash = 'jobs';
    };
    return button;
  });
  byId('queue-preview').replaceChildren(...(rows.length ? rows : [
    node('p', 'queue-message', queued === 0 && scheduling === 0 ? 'Queue clear' : 'No waiting jobs in recent history'),
    node('p', 'empty', queued === 0 && scheduling === 0 ? 'No jobs waiting for a worker.' : 'See worker capacity for controller totals.'),
  ]));
}

function jobName(row) {
  return [row.operation === 'Other' ? '' : row.operation, `#${int(row.job.id) ?? '?'}`].filter(Boolean).join(' ');
}

function ribbon(values, labels = phases) {
  const bar = node('div', 'ribbon');
  bar.setAttribute('aria-hidden', 'true');
  values.forEach((value, i) => {
    if (!value) return;
    const part = node('span', `phase-${i}`);
    part.style.flexGrow = String(value);
    part.title = `${labels[i]} · ${duration(value)}`;
    bar.append(part);
  });
  return bar;
}

function phaseLabels(values, samples = null, labels = phases) {
  return node('dl', 'phase-labels', ...values.map((value, i) =>
    node('div', `phase-${i}`, node('dt', '', labels[i]),
      node('dd', '', duration(value)), samples ? node('small', '', `${samples[i]} observed`) : null)));
}

function cacheFacts(timings, attempt = false) {
  const c = cacheStats(timings);
  const count = n => timings.length === 1 ? 'Yes' : `${n} of ${timings.length} attempts`;
  const facts = [];
  if (c.hits !== null) {
    facts.push(['Git blob hits', c.rate === null ? 'No lookups' : `${percent.format(c.rate)} · ${c.hits} hits / ${c.misses} misses`]);
  }
  if (c.reused !== null) facts.push(['Blob downloads avoided', bytes(c.reused)]);
  if (c.downloaded !== null) facts.push(['Source downloaded', bytes(c.downloaded)]);
  if (c.uploaded !== null) facts.push(['Source uploaded', bytes(c.uploaded)]);
  if (c.mirrors) facts.push(['Source mirror', count(c.mirrors)]);
  if (attempt) {
    facts.push(['Command cache', replayStatus(timings[0])]);
    if (c.hits === null) facts.push(['Git blob hits', 'Not measured']);
  } else if (c.fresh) facts.push(['Command cache bypassed', count(c.fresh)]);
  return facts.length ? detailValues('cache-facts', facts) : null;
}

function renderMeans(rows) {
  const complete = rows.filter(r => r.finished && r.elapsed !== null);
  const totals = complete.map(r => r.elapsed);
  const timings = complete.flatMap(r => r.attempts.map(a => a.timing));
  const waits = complete.map(r => r.wait);
  const peak = totals.length ? Math.max(...totals) : null;
  banner(`Recent jobs · ${complete.length} finished`, totals.length ? `${duration(mean(totals))} avg per job` : 'Job activity',
    totals.length ? `Longest ${duration(peak)} · ${duration(mean(waits))} avg first wait` : 'No finished jobs in this selection.');
  const content = byId('phase-summary');
  if (!timings.length) {
    content.replaceChildren(node('p', 'empty', 'No recorded attempt timings in this selection.'));
    return;
  }
  const parts = timings.map(breakdown);
  const columns = phases.map((_, i) => parts.map(row => row[i]).filter(x => x !== null));
  const means = columns.map(mean);
  const cache = cacheFacts(timings);
  content.replaceChildren(ribbon(columns.map(knownSum)), phaseLabels(means, columns.map(values => values.length)),
    node('p', 'small-label', `${timings.length} recorded attempts · Bar shows total time share. Averages exclude missing phases.`));
  if (cache) content.append(cache);
}

function attemptDetail(attempt) {
  const t = attempt.timing;
  const values = breakdown(t);
  const title = [`Attempt ${attempt.number}`, attempt.outcome, attempt.worker, attempt.platform, duration(t.total_ms)].filter(Boolean);
  const labels = phaseLabels(values);
  const details = node('section', 'attempt', node('h3', '', title.join(' · ')), ribbon(values), labels);
  const total = knownSum(values);
  if (total && total === int(t.total_ms)) {
    const slider = node('input', 'phase-cursor');
    slider.type = 'range';
    slider.min = 0;
    slider.max = total;
    slider.value = view.cursors.get(attempt.number) ?? 0;
    slider.setAttribute('aria-label', 'Explore recorded phase durations');
    const readout = node('output', 'phase-readout');
    const update = () => {
      const time = Number(slider.value);
      let start = 0;
      const index = values.findIndex(value => {
        if (value && start + value > Math.min(time, total - 1)) return true;
        start += value ?? 0;
        return false;
      });
      const text = `${duration(time)} · ${phases[index]} · ${duration(values[index])} (${percent.format(values[index] / total)})`;
      readout.textContent = text;
      slider.setAttribute('aria-valuetext', text);
      labels.querySelectorAll(':scope > div').forEach((item, i) => item.classList.toggle('highlight', i === index));
    };
    slider.oninput = () => {
      view.cursors.set(attempt.number, slider.value);
      update();
    };
    slider.dataset.attempt = attempt.number;
    details.querySelector('.ribbon').after(slider, readout);
    update();
  }
  const parts = connectionParts(t);
  if (parts.length) {
    const names = ['Dagger session', 'Network checks', 'Other'];
    const heading = int(t.connection_ms) === null ? 'Connection' : `Connection · ${duration(t.connection_ms)}`;
    details.append(node('section', 'connection-detail', node('h3', '', heading),
      ribbon(parts, names), phaseLabels(parts, null, names)));
  }
  if (int(t.aws_start_to_ready_ms) !== null) {
    const startup = node('progress');
    startup.max = Math.max(1, int(t.queue_ms) ?? 0, t.aws_start_to_ready_ms);
    startup.value = t.aws_start_to_ready_ms;
    startup.setAttribute('aria-label', 'EC2 startup within admission');
    details.append(node('div', 'startup', `EC2 start to ready · ${duration(t.aws_start_to_ready_ms)}`, startup));
  }
  details.append(cacheFacts([t], true));
  return details;
}

function jobDetail(row, charts) {
  const {attempts, job, worker, samples} = row;
  const info = [['Started', job.started_ms], ['Finished', job.finished_ms]]
    .filter(([, value]) => int(value) !== null).map(([key, value]) => `${key} ${new Date(value).toLocaleTimeString()}`);
  const detail = node('div', 'job-detail', node('div', 'timeline-head', node('h3', '', 'Job timeline'),
    node('small', '', info.join(' · '))));
  if (attempts.length) {
    if (attempts[0].number > 1) detail.append(node('p', 'small-label', 'Earlier attempts unavailable.'));
    detail.append(...attempts.map(attemptDetail));
  } else {
    const wait = int(row.wait);
    const after = job.started_ms != null && wait !== null && row.elapsed !== null && row.elapsed >= wait ? row.elapsed - wait : null;
    detail.append(ribbon([wait, null, null, null, null, null, after]),
      node('p', 'small-label', `First wait ${duration(wait)} · After start ${duration(after)} · No recorded attempt breakdown.`));
  }
  if (samples.some(series => series.length)) {
    const tracks = node('div', 'resource-tracks');
    samples.forEach((series, i) => {
      if (!series.length) return;
      const chart = node('canvas', 'reading-chart');
      chart.setAttribute('aria-hidden', 'true');
      const key = i ? 'memory' : 'cpu';
      const average = series.reduce((n, p) => n + p.value, 0) / series.length;
      tracks.append(node('div', '', node('h3', '', `Worker ${i ? 'RAM' : 'CPU'} · ${percentReading(average)} avg`),
        chart, node('small', '', `${series.length} samples · shared worker`)));
      charts.push(() => drawMetricChart(chart, series, {from: job.started_ms, to: Math.max(job.started_ms + 1, row.end)},
        readingWindow(worker[key], view.day).chartGap));
    });
    detail.append(tracks);
  } else detail.append(node('p', 'small-label', 'No worker samples matched this run.'));
  return detail;
}

function renderRecent(selection) {
  const all = recentJobs(selection.included, view.day);
  const select = byId('operation');
  const options = [...new Set(all.map(r => r.operation))].sort();
  if (!options.includes(view.operation)) view.operation = '';
  select.replaceChildren(new Option('All jobs', ''), ...options.map(name => new Option(name, name)));
  select.value = view.operation;
  select.parentElement.hidden = options.length < 2;
  const rows = all.filter(r => !view.operation || r.operation === view.operation);
  renderMeans(rows);
  const list = byId('recent-jobs');
  for (const chart of list.querySelectorAll('canvas')) stopObserving(chart);
  const focused = document.activeElement?.dataset.job;
  const cursor = document.activeElement?.dataset.attempt;
  label('recent-job-coverage', `${rows.length} shown · latest 25 per controller`);
  const headings = ['Job', 'Status', 'Total', 'First wait', 'Execution', 'Worker CPU', 'Worker RAM'];
  const header = node('div', 'job-grid job-head', ...headings.map(h => node('span', '', h)));
  const charts = [];
  const items = rows.map(row => {
    const {job, key, samples} = row;
    const resource = samples.map(series => series.length ? percentReading(Math.max(...series.map(p => p.value))) : '—');
    const meta = [row.controller.label, job.worker].filter(Boolean).join(' · ');
    const submitted = int(job.submitted_ms);
    const stamp = submitted === null ? null : node('time', '', jobDate.format(submitted));
    if (stamp) {
      stamp.dateTime = new Date(submitted).toISOString();
      stamp.title = `Submitted · ${age(submitted) ?? jobDate.format(submitted)}`;
    }
    const name = node('span', 'job-name', node('strong', '', jobName(row)), stamp, node('small', '', meta));
    const values = [row.elapsed, row.wait, row.execution].map(duration).concat(resource);
    const button = node('button', 'job-grid job-row', name, statusTag(job.status),
      ...values.map((v, i) => node('span', 'job-value', node('small', '', headings[i + 2]), v)), node('span', 'chevron', '⌄'));
    button.dataset.job = key;
    const open = key === view.jobKey;
    button.setAttribute('aria-expanded', String(open));
    button.onclick = () => {
      view.cursors.clear();
      view.jobKey = open ? null : key;
      renderRecent(selection);
    };
    return node('div', 'job-record', button, open ? jobDetail(row, charts) : null);
  });
  list.replaceChildren(...(items.length ? [header, ...items] : [node('p', 'empty', 'No recent jobs reported.')]));
  charts.forEach(draw => draw());
  if (cursor) [...list.querySelectorAll('input')].find(b => b.dataset.attempt === cursor)?.focus({preventScroll: true});
  if (focused) [...list.querySelectorAll('button')].find(b => b.dataset.job === focused)?.focus({preventScroll: true});
}

function renderJobs(selection, outcomes) {
  renderJobSummary('jobs', selection, outcomes);
  const rows = outcomes?.buckets.map(bucket => [
    time.format(bucket.start_ms), bucket.succeeded, bucket.failed, bucket.interrupted, bucket.cancelled,
  ]) ?? [];
  byId('hourly-counts').replaceChildren(rows.length
    ? dataTable(['Hour', 'Succeeded', 'Failed', 'Interrupted', 'Canceled'], rows)
    : node('p', 'empty', 'No hourly counts reported.'));
  renderRecent(selection);
}

function percentReading(value) {
  return Number.isFinite(value) && value >= 0 && value <= 100 ? `${decimal.format(value)}%` : '—';
}

function detailValues(className, values) {
  return node('dl', className, ...values.map(([name, value]) => node('div', '', node('dt', '', name), node('dd', '', value))));
}

function buildReading(worker, name, reading) {
  const now = Date.now();
  const current = currentReading(worker, reading, view.day, now);
  const dimensions = [['Now', percentReading(current)], ['Average', percentReading(reading?.average)], ['p95', percentReading(reading?.p95)]];
  const points = records(reading?.points)
    .filter(point => int(point.at_ms) !== null && point.at_ms >= view.day.from && point.at_ms < view.day.to && percentReading(point.value) !== '—')
    .sort((left, right) => left.at_ms - right.at_ms);
  const count = int(reading?.samples);
  const expected = int(reading?.expected_samples);
  const observed = age(reading?.observed_ms);
  const note = [count !== null && `${count}${expected ? ` of ${expected}` : ''} samples today`, observed && `Last sample ${observed}`,
    current === null && count > 0 && 'Current sample unavailable'].filter(Boolean).join(' · ');
  const detail = node('section', 'reading', node('h3', '', name), detailValues('reading-values', dimensions));
  let chart = null;
  if (points.length) {
    chart = node('canvas', 'reading-chart');
    chart.setAttribute('aria-hidden', 'true');
    detail.append(chart);
  }
  detail.append(node('p', 'reading-source', note || 'No fresh samples reported.'));
  return {detail, chart, points, maxGap: readingWindow(reading, view.day, now).chartGap};
}

function ram(mib) {
  return mib % 1024 === 0 ? `${mib / 1024} GiB` : `${mib} MiB`;
}

function resourceSummary(worker) {
  const {mode, cpu, memory, host} = worker.resources;
  const scope = {vm: 'per VM', limited: 'per slot', shared: 'shared', unknown: 'limits unknown'}[mode];
  if (cpu && memory) return `${cpu} vCPU · ${ram(memory)} RAM · ${scope}`;
  if (host) return `${host.cpu} vCPU · ${ram(host.memory)} RAM · host default · ${scope}`;
  return mode === 'shared' ? 'Shared CPU and RAM' : 'Slot limits unavailable';
}

function resourceDetail(worker) {
  const {mode, cpu, memory, host} = worker.resources;
  const shared = mode === 'shared';
  const useHost = !cpu && host;
  const cores = useHost ? host.cpu : cpu;
  const size = useHost ? host.memory : memory;
  const heading = useHost ? 'Instance defaults' : shared ? 'Shared VM resources' : 'Resources per slot';
  const note = {
    vm: 'Each leased slot gets a separate VM with this allocation.',
    limited: 'Each slot has a dedicated Dagger engine with CPU and memory limits.',
    shared: 'Slots share one engine. Buildpool sets no individual CPU or RAM cap.',
    unknown: 'Per-slot limits were not reported.',
  }[mode];
  const facts = detailValues('resource-limits', [
    ['CPU', cores ? `${cores} vCPU` : '—'],
    ['RAM', size ? ram(size) : '—'],
    ['Slot capacity', worker.slots ?? '—'],
  ]);
  return node('section', 'resource-detail', node('h3', '', heading), facts, node('p', 'small-label', note));
}

function renderWorkerDetail(worker) {
  const slotLabel = worker?.slots ?? '—';
  label('worker-detail-heading', worker?.name || 'Worker details');
  label('worker-provider', [worker?.controller.label, worker?.provider?.toUpperCase()].filter(Boolean).join(' · '));
  const content = byId('worker-detail');
  for (const chart of content.querySelectorAll('canvas')) stopObserving(chart);
  if (!worker) {
    content.replaceChildren(node('p', 'empty', 'No worker selected.'));
    return;
  }
  const state = statusTag(workerStatus(worker));
  const dimensions = [['State', state], ['Leased slots', worker.leased === null ? '—' : `${worker.leased} / ${slotLabel}`],
    ['Machine type', worker.instanceType || worker.platform || '—'],
    worker.localCheck ? ['Execution', worker.localCheck.kind === 'macos_base' ? 'On-demand Tart VM' : 'Persistent Linux VM']
      : ['Placement', [worker.zone, worker.market].filter(Boolean).join(' · ') || '—']];
  const readings = [buildReading(worker, 'CPU utilization', worker.cpu), buildReading(worker, 'Memory utilization', worker.memory)];
  const diagnostics = [];
  if (worker.localCheck) {
    const check = worker.localCheck;
    const name = check.kind === 'macos_base' ? 'Tart base image' : 'Dagger engine';
    const result = check.passed ? 'passed' : 'failed';
    const model = check.kind === 'macos_base' ? 'Each job gets a fresh VM from the base image.'
      : 'The engine stays running between jobs.';
    diagnostics.push(node('p', 'panel-note', `${name} check ${result} · ${age(check.observed_ms) ?? 'time unavailable'}. ${model}`));
  }
  if (worker.controller.status !== 'live') diagnostics.push(node('p', 'panel-note', 'Last known worker observation.'));
  if (worker.controller.telemetry_error) diagnostics.push(node('p', 'panel-note', 'This controller could not collect telemetry.'));
  if (worker.cost) {
    const perHour = formatUsd(currentWorkerRate(worker), true);
    const priced = int(worker.cost.priced_ms);
    const running = int(worker.cost.running_ms);
    const coverage = int(worker.cost.coverage_ms);
    const observed = age(worker.cost.price_observed_ms);
    const costFacts = [`Estimated rate ${perHour}${perHour === '—' ? '' : '/hr'}`, observed && `Price checked ${observed}`,
      coverage !== null && `${span(coverage)} observed today`, priced !== null && running > priced && `${span(running - priced)} unpriced runtime`];
    diagnostics.push(node('p', 'panel-note', costFacts.filter(Boolean).join(' · ')));
  }
  content.replaceChildren(detailValues('worker-facts', dimensions), resourceDetail(worker), ...diagnostics, ...readings.map(reading => reading.detail));
  for (const reading of readings) {
    if (reading.chart) drawMetricChart(reading.chart, reading.points, view.day, reading.maxGap);
  }
}

function workerRow(worker, preview = false) {
  const meta = [preview && view.controllers.length > 1 && worker.controller.label, worker.instanceType, worker.platform].filter(Boolean).join(' · ');
  const resources = preview ? '' : resourceSummary(worker);
  const description = node('span', '', node('strong', '', worker.name), meta ? node('small', '', meta) : null,
    resources ? node('small', 'resource-summary', resources) : null);
  const slots = worker.leased === null ? '—' : worker.slots === null ? String(worker.leased) : `${worker.leased} / ${worker.slots}`;
  const badge = statusTag(workerStatus(worker));
  const button = node('button', 'worker-row', description, badge, slotMeter(worker));
  if (!preview) button.dataset.worker = worker.key;
  button.type = 'button';
  if (!preview) button.setAttribute('aria-pressed', String(worker.key === view.workerKey));
  button.setAttribute('aria-label', [worker.name, badge.textContent, `${slots} leased slots`, resources].filter(Boolean).join(', '));
  button.addEventListener('click', () => {
    view.workerKey = worker.key;
    if (preview) {
      location.hash = 'workers';
      return;
    }
    renderWorkers(selectedControllers(view.controllers, view.controllerIndex));
  });
  return button;
}

function renderWorkers(selection) {
  const rows = selection.eligible.map(controller => [controller, workerModels(controller).filter(worker => worker.present)]);
  const workers = rows.flatMap(([, group]) => group);
  const worker = workers.find(item => item.key === view.workerKey) || workers[0];
  view.workerKey = worker?.key || null;
  const leased = knownSum(selection.included.map(c => capacity(c).leased));
  banner('Worker capacity', leased === null ? 'Worker inventory' : `${leased} leased slots`,
    `${slotSummary(selection.included)} · ${workers.length} workers listed`);
  const focused = document.activeElement?.dataset.worker;
  const groups = rows.map(([controller, list]) => {
    const title = node('h3', '', controller.label, statusTag(controllerState(controller)));
    return node('section', 'worker-group', title, ...(list.length ? list.map(worker => workerRow(worker))
      : [node('p', 'empty', waitingForSnapshot(controller) ? 'Waiting for worker inventory.'
        : controller.status === 'live' ? 'No workers reported.' : 'Worker inventory unavailable.')]));
  });
  byId('worker-directory').replaceChildren(...(groups.length ? groups : [node('p', 'empty', 'No controllers returned.')]));
  if (focused) [...byId('worker-directory').querySelectorAll('.worker-row')].find(button => button.dataset.worker === focused)?.focus({preventScroll: true});
  label('worker-count', workers.length ? `${workers.length} ${workers.length === 1 ? 'worker' : 'workers'}` : '');
  renderWorkerDetail(worker);
}

function render() {
  renderScope();
  const selection = selectedControllers(view.controllers, view.controllerIndex);
  renderCoverage(selection);
  label('date-label', `${date.format(view.day.from)} · ${time.formatToParts(view.day.from).find(part => part.type === 'timeZoneName')?.value ?? ''}`);
  const observed = view.controllers.filter(controller => controller.status === 'live').length;
  label('refresh-state', view.requestFailed ? 'Offline' : view.loading || !observed && view.controllers.some(waitingForSnapshot) ? 'Connecting' : `${observed} live`);
  if (view.page === 'overview') {
    renderPool(selection);
    renderCapacity(selection);
    renderSpending(selection);
    renderControllers(selection);
    renderJobSummary('overview', selection, jobOutcomes(selection.included, view.day));
  } else if (view.page === 'workers') {
    renderWorkers(selection);
  } else {
    renderJobs(selection, jobOutcomes(selection.included, view.day));
  }
}

function goToSection() {
  const hash = location.hash.slice(1);
  if (hash === 'workspace') return;
  const nextPage = Object.hasOwn(titles, hash) ? hash : 'overview';
  const changed = nextPage !== view.page;
  view.page = nextPage;
  label('page-title', titles[view.page]);
  window.document.title = `${titles[view.page]} · Buildpool`;
  for (const link of navLinks) {
    if (link.dataset.page === view.page) link.setAttribute('aria-current', 'page');
    else link.removeAttribute('aria-current');
  }
  for (const section of sections) section.hidden = section.dataset.view !== view.page;
  render();
  if (changed) {
    window.scrollTo(0, 0);
    byId('page-title').focus({preventScroll: true});
  }
}

async function refresh(manual = false) {
  if (view.refreshing) return;
  clearTimeout(view.timer);
  view.refreshing = true;
  byId('refresh').setAttribute('aria-busy', 'true');
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 18_000);
  const day = localDay();
  const query = new URLSearchParams({from_ms: String(day.from), to_ms: String(day.to)});
  try {
    const response = await fetch(`/api/state?${query}`, {signal: abort.signal, cache: 'no-store'});
    if (!response.ok) throw new Error(`Dashboard returned ${response.status}`);
    const payload = await response.json();
    if (!Array.isArray(payload?.controllers)) throw new Error('Missing controller observations');
    view.controllers = controllerModels(payload);
    view.requestFailed = false;
  } catch {
    view.controllers = view.controllers.map(controller => ({
      ...controller, refreshing: false, telemetry_refreshing: false, status: controller.snapshot ? 'stale' : 'unavailable',
    }));
    view.requestFailed = true;
  } finally {
    clearTimeout(timeout);
    view.loading = false;
    view.refreshing = false;
    view.day = day;
    byId('refresh').removeAttribute('aria-busy');
    render();
    if (manual) label('status-announcement', view.requestFailed ? 'Dashboard update unavailable.' : `Dashboard updated at ${timeOfDay.format(new Date())}.`);
    const firstObservationPending = view.controllers.some(controller => waitingForSnapshot(controller)
      || controller.telemetry_refreshing === true && !controller.telemetry);
    view.timer = setTimeout(refresh, firstObservationPending ? 1000 : 15_000);
  }
}

byId('operation').addEventListener('change', event => {
  view.operation = event.target.value;
  view.jobKey = null;
  render();
});
byId('controller-scope').addEventListener('change', event => {
  view.controllerIndex = event.target.value === '' ? null : Number(event.target.value);
  view.workerKey = null;
  view.jobKey = null;
  view.operation = '';
  render();
});
byId('refresh').addEventListener('click', () => refresh(true));
window.addEventListener('hashchange', goToSection);
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible') refresh();
});
goToSection();
refresh();

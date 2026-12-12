const OBSERVED_BOX_STATES = new Set(['ready', 'busy', 'idle', 'running', 'draining', 'retiring', 'paused']);
const READY_BOX_STATES = new Set(['ready', 'busy', 'idle']);
const OUTCOMES = ['succeeded', 'failed', 'interrupted', 'cancelled'];
const HOUR_MS = 60 * 60 * 1000;
const FRESH_INVENTORY_MS = 120_000;
const MAX_BROWSER_POINTS = 360;

export function localDay(now = new Date()) {
  return {
    from: new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime(),
    to: new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1).getTime(),
  };
}

export function int(value) {
  return Number.isSafeInteger(value) && value >= 0 ? value : null;
}

export function records(value) {
  return Array.isArray(value) ? value.filter(row => row && typeof row === 'object') : [];
}

export function knownSum(values) {
  const known = values.filter(value => value !== null);
  return known.length ? known.reduce((sum, value) => sum + value, 0) : null;
}

export function selectedControllers(input, controllerIndex) {
  const eligible = controllerIndex === null ? input : input.filter(controller => controller.index === controllerIndex);
  const snapshots = eligible.filter(controller => controller.snapshot);
  const live = snapshots.filter(controller => controller.status === 'live');
  const included = [];
  const seen = new Set();
  for (const controller of live.length ? live : snapshots) {
    const identity = controller.snapshot.controller_id;
    if (identity && seen.has(identity)) continue;
    if (identity) seen.add(identity);
    included.push(controller);
  }
  return {
    eligible,
    included,
    coverage: included.length === 0 ? 'unavailable' : live.length === 0 ? 'last known'
      : included.length !== eligible.length ? 'partial' : 'live',
  };
}

export function controllerModels(payload) {
  return records(payload?.controllers).map((record, index) => ({
    ...record,
    index,
    label: typeof record.label === 'string' && record.label ? record.label : `Controller ${index + 1}`,
    status: record.status === 'live' || record.status === 'stale' ? record.status : 'unavailable',
    snapshot: record.snapshot?.schema_version === 1 ? record.snapshot : null,
  }));
}

function inventoryState(info, controller) {
  const state = info.state || 'unknown';
  if (state !== 'unknown' || info.provider !== 'mac') return state;
  if (['paused', 'retiring', 'draining'].includes(info.maintenance)) return info.maintenance;
  const check = info.local_check;
  if (!check || typeof check.passed !== 'boolean') return state;
  // Studio checks run every five minutes. Allow one missed poll.
  if (controller.status !== 'live' || !fresh(check.observed_ms, Date.now(), 600_000)) return 'check_stale';
  if (!check.passed) return 'check_failed';
  if (check.kind === 'linux_engine') return 'running';
  if (check.kind === 'macos_base') return 'base_present';
  return state;
}

// Activity labels are separate from lifecycle so a Tart template never
// counts as a running VM in the capacity and telemetry calculations.
export function workerStatus(worker) {
  if (worker.provider !== 'mac' || !['running', 'base_present'].includes(worker.state)) return worker.state;
  if (worker.controller.status !== 'live' || int(worker.leased) === null) return 'unknown';
  return worker.leased > 0 ? 'busy' : 'standby';
}

// Published defaults, not measured capacity or per-slot quotas.
// https://aws.amazon.com/ec2/instance-types/c7i/
const c7iDefaults = new Map([
  ['c7i.large', 2], ['c7i.xlarge', 4], ['c7i.2xlarge', 8], ['c7i.4xlarge', 16],
  ['c7i.8xlarge', 32], ['c7i.12xlarge', 48], ['c7i.16xlarge', 64],
  ['c7i.24xlarge', 96], ['c7i.48xlarge', 192],
]);

function slotResources(info, metric) {
  const profile = info?.slot_profile;
  const aws = info?.provider === 'aws';
  const defaults = aws && c7iDefaults.get(metric?.instance_type);
  const host = defaults ? {cpu: defaults, memory: defaults * 2048} : null;
  if (aws && metric?.lifecycle && Object.hasOwn(metric, 'vcpu_per_slot') && Object.hasOwn(metric, 'memory_mib_per_slot')) {
    const cpu = int(metric.vcpu_per_slot);
    const memory = int(metric.memory_mib_per_slot);
    if (cpu && memory) return {mode: 'limited', cpu, memory, host};
    if (metric.vcpu_per_slot === null && metric.memory_mib_per_slot === null) return {mode: 'shared', host};
    return {mode: 'unknown', host};
  }
  const cpu = int(profile?.cpu);
  const memory = int(profile?.memory_mib);
  if (cpu && memory && ['vm', 'limited', 'shared'].includes(profile.mode)) {
    return {mode: profile.mode, cpu, memory, host};
  }
  return {mode: profile?.mode === 'shared' ? 'shared' : 'unknown', host};
}

export function workerModels(controller) {
  const known = new Map();
  for (const worker of records(controller.snapshot?.workers)) {
    if (typeof worker.id === 'string') known.set(worker.id, worker);
  }
  const sampled = new Map();
  for (const metric of records(controller.telemetry?.workers)) {
    if (typeof metric.worker === 'string') sampled.set(metric.worker, metric);
  }
  return Array.from(new Set([...known.keys(), ...sampled.keys()]), id => {
    const info = known.get(id);
    const metric = sampled.get(id);
    return {
      key: JSON.stringify([controller.index, id]),
      id,
      controller,
      name: info?.name || metric?.name || id,
      provider: info?.provider || metric?.provider,
      platform: info?.platform || metric?.platform,
      present: Boolean(info),
      resources: slotResources(info, metric),
      localCheck: info?.local_check,
      state: info ? inventoryState(info, controller) : metric?.state || metric?.lifecycle || 'unknown',
      telemetryLifecycle: metric?.lifecycle,
      slots: int(info?.slots),
      leased: int(info?.leased),
      instanceType: info?.instance_type || metric?.instance_type,
      zone: info?.availability_zone || info?.zone || metric?.availability_zone || metric?.zone,
      market: info?.market || metric?.market,
      cpu: metric?.cpu,
      memory: metric?.memory,
      cost: metric?.cost,
      physicalId: metric?.physical_id || info?.physical_id,
    };
  });
}

function lifecycle(state) {
  if (OBSERVED_BOX_STATES.has(state)) return 'running';
  if (state === 'pending') return 'starting';
  if (['shutting-down', 'terminated', 'gone'].includes(state)) return 'offline';
  if (['starting', 'stopping', 'stopped', 'offline'].includes(state)) return state;
  return null;
}

function fresh(at, now, maxAge = FRESH_INVENTORY_MS) {
  return int(at) !== null && at <= now + 60_000 && now - at <= maxAge;
}

function freshTelemetry(controller, now) {
  return controller.status === 'live' && !controller.telemetry_error
    && fresh(controller.snapshot?.observed_at_ms, now) && fresh(controller.telemetry?.observed_ms, now);
}

function matchingLifecycle(worker) {
  const inventoryState = lifecycle(worker.state);
  return inventoryState && inventoryState === lifecycle(worker.telemetryLifecycle) ? inventoryState : null;
}

export function readingWindow(reading, day, now = Date.now()) {
  const elapsed = Math.max(0, Math.min(day.to, now) - day.from);
  const expected = int(reading?.expected_samples);
  const cadence = expected && elapsed ? Math.max(30_000, Math.ceil(elapsed / expected)) : 60_000;
  const downsample = Math.max(1, Math.ceil((int(reading?.samples) ?? 0) / MAX_BROWSER_POINTS));
  return {maxCurrentAge: Math.max(FRESH_INVENTORY_MS, cadence * 3), chartGap: cadence * 3 * downsample};
}

export function currentReading(worker, reading, day, now = Date.now()) {
  const {maxCurrentAge} = readingWindow(reading, day, now);
  if (!worker.present || !freshTelemetry(worker.controller, now) || matchingLifecycle(worker) !== 'running'
    || !fresh(reading?.observed_ms, now, maxCurrentAge)) return null;
  return Number.isFinite(reading?.current) && reading.current >= 0 && reading.current <= 100 ? reading.current : null;
}

export function currentWorkerRate(worker, now = Date.now()) {
  const state = matchingLifecycle(worker);
  const cost = worker.cost;
  const quotedRate = cost?.currency === 'USD' ? int(cost.hourly_micro_usd) : null;
  return worker.present && state && freshTelemetry(worker.controller, now) && fresh(cost?.observed_ms, now)
    && (state === 'running' || quotedRate === 0) ? quotedRate : null;
}

export function capacity(controller) {
  const workers = workerModels(controller).filter(worker => worker.present);
  const up = workers.filter(worker => OBSERVED_BOX_STATES.has(worker.state));
  const assignmentCandidates = up.filter(worker => READY_BOX_STATES.has(worker.state) || worker.state === 'running');
  const unknown = workers.filter(worker => ['unknown', 'check_stale'].includes(worker.state)).length;
  const leaseFreePartial = unknown > 0 || assignmentCandidates.some(worker => worker.leased === null);
  const knownReadiness = workers.every(worker => READY_BOX_STATES.has(worker.state)
    ? worker.leased !== null : !['running', 'unknown', 'check_stale'].includes(worker.state));
  return {
    up: controller.snapshot ? up.length : null,
    leaseFree: knownSum(assignmentCandidates.map(worker => worker.leased === null ? null : Number(worker.leased === 0)))
      ?? (controller.snapshot && !leaseFreePartial ? 0 : null),
    leaseFreePartial,
    leasedUp: knownSum(up.map(worker => worker.leased)),
    upSlots: knownSum(up.map(worker => worker.slots)),
    knownReadiness,
    leased: workers.length ? knownSum(workers.map(worker => worker.leased)) : controller.snapshot ? 0 : null,
    starting: workers.filter(worker => worker.state === 'starting').length,
    unknown,
  };
}

function outcomeCounts(source) {
  const entries = OUTCOMES.map(key => [key, int(source?.[key])]);
  return entries.every(([, value]) => value !== null) ? Object.fromEntries(entries) : null;
}

function sumOutcomes(rows) {
  return Object.fromEntries(OUTCOMES.map(key => [key, rows.reduce((sum, row) => sum + row[key], 0)]));
}

export function jobOutcomes(controllers, day) {
  const reports = controllers.map(controller => ({jobs: controller.snapshot?.jobs, through: int(controller.snapshot?.observed_at_ms) ?? day.to}))
    .filter(({jobs}) => jobs?.from_ms === day.from && jobs?.to_ms === day.to && outcomeCounts(jobs));
  if (!reports.length) return null;
  const outcomes = sumOutcomes(reports.map(({jobs}) => outcomeCounts(jobs)));
  const completed = outcomes.succeeded + outcomes.failed + outcomes.interrupted;
  const buckets = new Map();
  for (const {jobs, through} of reports) {
    for (const bucket of records(jobs.buckets)) {
      const counts = outcomeCounts(bucket);
      const start = int(bucket.start_ms);
      if (start === null || start < day.from - HOUR_MS || start >= Math.min(day.to, through) || !counts) continue;
      buckets.set(start, sumOutcomes([buckets.get(start) || sumOutcomes([]), counts]));
    }
  }
  return {
    ...outcomes,
    completed,
    successRate: completed === 0 ? null : outcomes.succeeded / completed,
    partial: reports.length !== controllers.length,
    buckets: [...buckets].sort(([a], [b]) => a - b).map(([start_ms, row]) => ({start_ms, ...row})),
  };
}

export function awsCost(controllers, day, now = Date.now()) {
  const unique = new Map();
  let missingIdentity = false;
  let missingInventory = false;
  let completeAwsInventory = false;
  const elapsed = Math.min(day.to, Math.max(day.from, now)) - day.from;
  for (const controller of controllers) {
    const workers = workerModels(controller);
    const awsWorkers = workers.filter(worker => ['aws', 'ec2'].includes(worker.provider) || worker.cost?.currency === 'USD');
    const inventory = controller.telemetry?.aws_inventory;
    if (inventory?.configured === true) {
      const complete = inventory.complete === true && fresh(inventory.observed_ms, now) && freshTelemetry(controller, now);
      completeAwsInventory ||= complete;
      missingInventory ||= !complete || awsWorkers.some(worker => !worker.present && lifecycle(worker.telemetryLifecycle));
    } else if (inventory?.configured !== false && (controller.telemetry_error || inventory?.configured === null)) {
      missingInventory = true;
    }
    for (const worker of awsWorkers) {
      if (!worker.physicalId && controllers.length > 1) {
        missingIdentity = true;
        continue;
      }
      const id = worker.physicalId || worker.key;
      const cost = worker.cost;
      const exactDay = controller.telemetry?.from_ms === day.from && controller.telemetry?.to_ms === day.to;
      const reportedAt = int(cost?.observed_ms) ?? int(controller.telemetry?.observed_ms);
      const lag = reportedAt === null ? elapsed : Math.max(0, now - reportedAt);
      const knownSpan = int(cost?.coverage_ms);
      const priced = int(cost?.priced_ms);
      const running = int(cost?.running_ms);
      const rate = currentWorkerRate(worker, now);
      const accrued = exactDay && cost?.currency === 'USD' ? int(cost.accrued_micro_usd) : null;
      const covered = accrued !== null && knownSpan !== null && knownSpan >= elapsed - lag && priced !== null && priced === running;
      const last = unique.get(id);
      if (!last) {
        unique.set(id, {rate, accrued, covered, reportedAt, knownSpan, present: worker.present});
        continue;
      }
      const fresherRate = worker.present && (!last.present || (last.reportedAt ?? 0) < (reportedAt ?? 0)
        || last.reportedAt === reportedAt && last.rate === null && rate !== null);
      const betterCoverage = accrued !== null && (last.accrued === null || !last.covered && covered
        || last.covered === covered && (last.knownSpan ?? -1) < (knownSpan ?? -1));
      unique.set(id, {
        rate: fresherRate ? rate : last.rate,
        reportedAt: fresherRate ? reportedAt : last.reportedAt,
        accrued: betterCoverage ? accrued : last.accrued,
        covered: betterCoverage ? covered : last.covered,
        knownSpan: betterCoverage ? knownSpan : last.knownSpan,
        present: worker.present || last.present,
      });
    }
  }
  const entries = [...unique.values()];
  const current = entries.filter(entry => entry.present);
  const rate = current.length || !completeAwsInventory || missingInventory ? knownSum(current.map(entry => entry.rate)) : 0;
  const accrued = knownSum(entries.map(entry => entry.accrued));
  const currentRateIncomplete = missingIdentity || missingInventory || current.some(entry => entry.rate === null);
  const partial = currentRateIncomplete || entries.some(entry => !entry.covered);
  return {
    rate,
    accrued,
    partial,
    projected: rate === null || accrued === null || currentRateIncomplete ? null
      : accrued + Math.max(0, day.to - now) * rate / HOUR_MS,
  };
}

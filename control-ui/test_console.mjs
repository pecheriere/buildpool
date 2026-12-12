import assert from 'node:assert/strict';
import {test} from 'node:test';

import {awsCost, capacity, controllerModels, currentReading, currentWorkerRate, jobOutcomes, localDay, readingWindow, selectedControllers, workerModels, workerStatus} from './static/observations.js';

const oneHour = 3_600_000;
const day = {from: 1_800_000_000_000, to: 1_800_086_400_000};
const now = day.from + 12 * oneHour;

function controller(label, status, id, snapshot = {}, telemetry = undefined) {
  return {label, status, snapshot: {schema_version: 1, controller_id: id, observed_at_ms: now, ...snapshot}, telemetry};
}

test('uses local midnight through next midnight, including a daylight saving transition', () => {
  process.env.TZ = 'America/Los_Angeles';
  assert.deepEqual(localDay(new Date('2026-03-08T20:15:00Z')), {
    from: Date.parse('2026-03-08T08:00:00Z'), to: Date.parse('2026-03-09T07:00:00Z'),
  });
});

test('excludes duplicate and stale sources from a live rollup and retains a selected cached view', () => {
  const sources = controllerModels({controllers: [
    controller('Builds', 'stale', 'builds'),
    controller('CI', 'live', 'ci'),
    controller('CI duplicate', 'live', 'ci'),
    {label: 'Other', status: 'unavailable'},
  ]});
  for (const [selected, mode, labels] of [[null, 'partial', ['CI']], [0, 'last known', ['Builds']], [3, 'unavailable', []]]) {
    const result = selectedControllers(sources, selected);
    assert.equal(result.coverage, mode);
    assert.deepEqual(result.included.map(source => source.label), labels);
  }
});

test('counts lease-free live workers and marks provider-running readiness unknown', () => {
  const [source] = controllerModels({controllers: [controller('CI', 'live', 'ci', {
    workers: [
      {id: 'ready', state: 'ready', slots: 4, leased: 0},
      {id: 'aws-running', state: 'running', slots: 4, leased: 0},
      {id: 'stopping', state: 'stopping', slots: 4, leased: 2},
      {id: 'unknown', state: 'unknown', slots: 2},
    ],
  }, {workers: [{worker: 'retired', lifecycle: 'running'}]})]});
  assert.deepEqual(capacity(source), {up: 2, leaseFree: 2, leaseFreePartial: true, leasedUp: 0, upSlots: 8,
    knownReadiness: false, leased: 2, starting: 0, unknown: 1});
  const [stopped] = controllerModels({controllers: [controller('CI', 'live', 'ci', {
    workers: [{id: 'stopped', state: 'stopped', slots: 4, leased: 0}],
  })]});
  assert.equal(capacity(stopped).leaseFree, 0);
  assert.equal(capacity(stopped).leaseFreePartial, false);
});

test('weights success by jobs, retains interrupted outcomes, and rejects mismatched periods', () => {
  function report(succeeded, failed, interrupted, cancelled, bounds = day) {
    const counts = {succeeded, failed, interrupted, cancelled};
    return {from_ms: bounds.from, to_ms: bounds.to, ...counts, buckets: [
      {start_ms: day.from, ...counts},
      {start_ms: day.to - oneHour, succeeded: 0, failed: 0, interrupted: 0, cancelled: 0},
    ]};
  }
  const sources = controllerModels({controllers: [
    controller('Builds', 'live', 'builds', {jobs: report(1, 1, 0, 3)}),
    controller('CI', 'live', 'ci', {jobs: report(9, 0, 1, 0)}),
    controller('Old report', 'live', 'old', {jobs: report(100, 0, 0, 0, {from: day.from - oneHour, to: day.from})}),
  ]});
  assert.deepEqual(jobOutcomes(sources, day), {
    succeeded: 10, failed: 1, interrupted: 1, cancelled: 3, completed: 12, successRate: .8333333333333334,
    partial: true, buckets: [{start_ms: day.from, succeeded: 10, failed: 1, interrupted: 1, cancelled: 3}],
  });
  assert.equal(jobOutcomes(sources.slice(2), day), null);
});

test('counts a physical EC2 instance once and retains retired spend without adding retired rate', () => {
  function telemetry(worker, id, rate, accrued, coverage, priced, running, observed = now) {
    return {worker, physical_id: id, provider: 'aws', lifecycle: rate === null ? null : 'running', cost: {currency: 'USD', hourly_micro_usd: rate,
      accrued_micro_usd: accrued, coverage_ms: coverage, priced_ms: priced, running_ms: running, observed_ms: observed}};
  }
  const bounds = {from_ms: day.from, to_ms: day.to, observed_ms: now};
  const sources = controllerModels({controllers: [
    controller('Builds', 'live', 'builds', {workers: [{id: 'present', provider: 'aws', state: 'running'}]}, {...bounds, workers: [
      telemetry('present', 'ec2/app', 840_000, 5_000_000, 12 * oneHour, 10 * oneHour, 10 * oneHour),
      telemetry('retired', 'ec2/retired', null, 1_000_000, 2 * oneHour, oneHour, 2 * oneHour),
    ]}),
    controller('CI', 'live', 'ci', {workers: [{id: 'other-alias', provider: 'aws', state: 'running'}]}, {...bounds, workers: [
      telemetry('other-alias', 'ec2/app', 810_000, null, 13 * oneHour, 8 * oneHour, 8 * oneHour, now - 1000),
    ]}),
  ]});
  assert.deepEqual(awsCost(sources, day, now), {rate: 840_000, accrued: 6_000_000, partial: true, projected: 16_080_000});
  assert.deepEqual(awsCost(sources, {from: day.from + oneHour, to: day.to + oneHour}, now), {
    rate: 840_000, accrued: null, partial: true, projected: null,
  });
  const [retiredOnly] = controllerModels({controllers: [controller('CI', 'live', 'ci', {workers: []}, {
    ...bounds, workers: [telemetry('retired', 'ec2/retired', null, 1_000_000, 2 * oneHour, oneHour, 2 * oneHour)],
  })]});
  assert.deepEqual(awsCost([retiredOnly], day, now), {rate: null, accrued: 1_000_000, partial: true, projected: null});
});

test('keeps measured history after a failed or mismatched current telemetry observation', () => {
  for (const [state, error, cacheAt, meterAt, result] of [
    ['draining', null, now, now, null],
    ['stopped', null, now, now, null],
    ['running', 'request timed out', now, now, null],
    ['running', null, now - 121_000, now, null],
    ['running', null, now, now - 121_000, 73],
    ['running', null, now, now - 61_000, 73],
  ]) {
    const newerThanInventory = state === 'draining';
    const metric = {current: 73, average: 61, p95: 86, samples: 700, expected_samples: 1440, observed_ms: meterAt};
    const raw = controller('CI', 'live', 'ci', {workers: [{id: 'worker', provider: 'aws', state}]}, {
      from_ms: day.from, to_ms: day.to, observed_ms: cacheAt, workers: [{worker: 'worker', physical_id: 'ec2/worker',
        lifecycle: newerThanInventory ? 'stopped' : 'running', cpu: metric, cost: {
          currency: 'USD', hourly_micro_usd: 480_000, accrued_micro_usd: 1_000_000, observed_ms: now,
          coverage_ms: 12 * oneHour, priced_ms: 2 * oneHour, running_ms: 2 * oneHour,
        }}],
    });
    raw.telemetry_error = error;
    const [source] = controllerModels({controllers: [raw]});
    const [worker] = workerModels(source);
    const expectedReading = meterAt < now - 120_000 ? null : result;
    assert.equal(currentReading(worker, worker.cpu, day, now), expectedReading);
    const rate = result === 73 ? 480_000 : null;
    assert.equal(currentWorkerRate(worker, now), rate);
    assert.deepEqual(awsCost([source], day, now), {
      rate, accrued: 1_000_000, partial: rate === null, projected: rate === null ? null : 6_760_000,
    });
  }
});

test('requires known fresh AWS inventory for a zero-fleet live rate and reports missing tiers', () => {
  const sources = (complete, observed_ms) => controllerModels({controllers: [
    controller('CI', 'live', 'ci', {workers: []}, {workers: [], observed_ms: now,
      aws_inventory: {configured: true, observed_ms, complete}}),
  ]});
  for (const [complete, observed, rate, partial] of [
    [true, now, 0, false], [false, now, null, true], [true, now - 121_000, null, true],
  ]) {
    assert.deepEqual(awsCost(sources(complete, observed), day, now), {rate, accrued: null, projected: null, partial});
  }
  const [priced] = controllerModels({controllers: [controller('Builds', 'live', 'builds', {workers: [
    {id: 'builder', state: 'running', provider: 'aws'},
  ]}, {from_ms: day.from, to_ms: day.to, observed_ms: now, workers: [
    {worker: 'builder', lifecycle: 'running', physical_id: 'ec2/builder', cost: {currency: 'USD', hourly_micro_usd: 100_000,
      accrued_micro_usd: 500_000, observed_ms: now, coverage_ms: 12 * oneHour, priced_ms: oneHour, running_ms: oneHour}},
  ]})]});
  assert.deepEqual(awsCost([...sources(false, now), priced], day, now), {
    rate: 100_000, accrued: 500_000, partial: true, projected: null,
  });
});

test('uses elapsed sampling cadence for sparse and downsampled metric series', () => {
  const sinceTwoHours = day.from + 2 * oneHour;
  assert.deepEqual(readingWindow({samples: 10, expected_samples: 240}, day, sinceTwoHours), {
    maxCurrentAge: 120_000, chartGap: 90_000,
  });
  assert.deepEqual(readingWindow({samples: 1440, expected_samples: 1440}, day, now), {
    maxCurrentAge: 120_000, chartGap: 360_000,
  });
});

import {breakdown, bytes, cacheStats, connectionParts, duration, mean, recentJobs, replayStatus} from './static/jobs.js';

test('connection is part of admission, overlapping startup is contextual, absent measurements stay unknown', () => {
  assert.deepEqual(breakdown({queue_ms: 350, connection_ms: 200, aws_start_to_ready_ms: 275,
    environment_ms: 30, source_sync_ms: 90, execution_request_ms: 400, export_ms: 20, total_ms: 1000}),
  [150, 200, 90, 30, 400, 20, 110]);
  assert.deepEqual(breakdown({queue_ms: 20, total_ms: 20}), [20, null, null, null, null, null, 0]);
  assert.equal(mean([null, 0, 20]), 10);
  assert.equal(mean([null]), null);
  assert.equal(duration(0), '0s');
  assert.equal(duration(null), '—');
  assert.equal(bytes(1048576), '1 MiB');
});

test('cache totals weight lookups, preserve measured zero and never infer savings from hits', () => {
  const stats = cacheStats([{source_blob_hits: 9, source_blob_misses: 1}, {source_blob_hits: 0,
    source_blob_misses: 10, source_downloaded_bytes: 0, source_file_cache: true}, {forced_execution: true}]);
  assert.deepEqual(stats, {hits: 9, misses: 11, rate: .45, downloaded: 0, reused: null, uploaded: null, mirrors: 1, fresh: 1});
  assert.equal(cacheStats([]).rate, null);
  assert.equal(cacheStats([{source_blob_hits: 1, source_blob_misses: 0, source_blob_reused_bytes: 123}]).reused, 123);
});

test('job history matches controller, time window and worker, and keeps retries together', () => {
  const base = {submitted_ms: now - 1000, started_ms: now - 900, finished_ms: now - 10, worker: 'box'};
  const attempt = number => ({number, timing: {execution_request_ms: 80}});
  const recent = [{id: 1, ...base, attempts: [attempt(1)]}, {id: 2, ...base, attempts: [attempt(1), attempt(2)]},
    {id: 3, status: 'queued', submitted_ms: now - 5}, {id: 4, ...base}];
  const jobs = {from_ms: day.from, to_ms: day.to, recent};
  const cpu = {points: [0, 11, 950].map(ms => ({at_ms: now - ms, value: 15}))};
  const sources = controllerModels({controllers: [
    controller('Builds', 'live', 'a', {jobs}, {workers: [{worker: 'box', cpu}]}),
    controller('CI', 'live', 'b', {jobs: {...jobs, recent: [recent[0]]}}),
    controller('Yesterday', 'live', 'c', {jobs: {...jobs, from_ms: 0}}),
  ]});
  const rows = recentJobs(sources, day);
  assert.equal(rows.length, 5);
  assert.equal(new Set(rows.map(r => r.key)).size, 5);
  assert.equal(rows[0].wait, 5);
  const retry = rows.find(r => r.job.id === 2);
  assert.equal(retry.execution, 160);
  assert.deepEqual(retry.samples, [[], []]);
  const single = rows.filter(r => r.job.id === 1);
  assert.deepEqual(single[0].samples, [[cpu.points[1]], []]);
  assert.deepEqual(single[1].samples, [[], []]);
  assert.equal(single[0].elapsed, 990);
  assert.equal(rows.find(r => r.job.id === 4).execution, null);
});

test('Studio checks distinguish a live engine from a Tart base and expire safely', () => {
  const observed_ms = Date.now();
  const worker = {id: 'studio', provider: 'mac', state: 'unknown', slots: 3, leased: 0,
    local_check: {kind: 'linux_engine', passed: true, observed_ms}};
  const base = {...worker, id: 'studio-macos', slots: 2, local_check: {...worker.local_check, kind: 'macos_base'}};
  const source = controller('Studio', 'live', 'studio', {workers: [worker, base]});
  const states = () => workerModels(source).map(workerStatus);
  assert.deepEqual(states(), ['standby', 'standby']);
  worker.leased = 1;
  base.leased = 1;
  assert.deepEqual(states(), ['busy', 'busy']);
  worker.leased = null;
  assert.deepEqual(states(), ['unknown', 'busy']);
  worker.leased = base.leased = 0;
  assert.deepEqual(workerModels(source).map(w => w.state), ['running', 'base_present']);
  assert.equal(capacity(source).upSlots, 3);
  assert.equal(capacity(source).unknown, 0);
  source.status = 'stale';
  assert.deepEqual(states(), ['check_stale', 'check_stale']);
  source.status = 'live';
  worker.local_check.passed = false;
  base.local_check.observed_ms -= 601000;
  assert.deepEqual(states(), ['check_failed', 'check_stale']);
  worker.maintenance = 'paused';
  base.state = 'offline';
  assert.deepEqual(states(), ['paused', 'offline']);
});

test('connection graph excludes overlapping startup and keeps absent substeps unknown', () => {
  assert.deepEqual(connectionParts({connection_ms: 206, dagger_session_ms: 81, network_checks_ms: 124,
    aws_start_to_ready_ms: 200}), [81, 124, 1]);
  assert.deepEqual(connectionParts({connection_ms: 100, network_checks_ms: 60}), [null, 60, 40]);
  assert.deepEqual(connectionParts({connection_ms: 0}), []);
  assert.deepEqual(connectionParts({connection_ms: 10, dagger_session_ms: 11}), [11, null, null]);
});

test('a source mirror or fast command does not establish a command replay hit', () => {
  assert.equal(replayStatus({source_file_cache: true, execution_request_ms: 1}), 'Hit or miss unreported');
  assert.equal(replayStatus({forced_execution: true}), 'Bypassed · forced run');
});

test('worker limits distinguish shared VM resources, per-job VMs and EC2 quotas', () => {
  const workers = [
    {id: 'linux', provider: 'mac', slots: 3, slot_profile: {mode: 'shared', cpu: 12, memory_mib: 24576}},
    {id: 'macos', provider: 'mac', slots: 2, slot_profile: {mode: 'vm', cpu: 6, memory_mib: 16384}},
    {id: 'limited', provider: 'aws', slots: 4},
    {id: 'shared', provider: 'aws', slots: 6},
    {id: 'older', provider: 'aws', slots: 2},
  ];
  const telemetry = {workers: [
    {worker: 'limited', lifecycle: 'running', vcpu_per_slot: 6, memory_mib_per_slot: 12288},
    {worker: 'shared', lifecycle: 'stopped', vcpu_per_slot: null, memory_mib_per_slot: null, instance_type: 'c7i.8xlarge'},
    {worker: 'older', lifecycle: 'running', instance_type: 'c7i.2xlarge'},
  ]};
  const rows = workerModels(controller('Studio', 'live', 'id', {workers}, telemetry));
  assert.deepEqual(rows.map(w => w.resources.mode), ['shared', 'vm', 'limited', 'shared', 'unknown']);
  assert.equal(rows[0].resources.cpu, 12);
  assert.equal(rows[1].resources.memory, 16384);
  assert.equal(rows[2].resources.memory, 12288);
  assert.equal(rows[3].resources.host.cpu, 32);
  assert.equal(rows[3].resources.cpu, undefined);
  assert.equal(rows[4].resources.host.memory, 16384);
});

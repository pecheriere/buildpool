import {int, knownSum, records, workerModels} from './observations.js';

export function duration(ms) {
  if (int(ms) === null) return '—';
  if (ms < 1000) return ms ? `${ms}ms` : '0s';
  if (ms < 10_000) return `${Number((ms / 1000).toFixed(1))}s`;
  const seconds = Math.floor(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  if (seconds >= 3600) return `${Math.floor(seconds / 3600)}h ${Math.floor(seconds / 60) % 60}m`;
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

export function bytes(n) {
  if (int(n) === null) return '—';
  const i = Math.min(3, Math.floor(Math.log2(n || 1) / 10));
  return `${Number((n / 1024 ** i).toFixed(1))} ${['B', 'KiB', 'MiB', 'GiB'][i]}`;
}

export function mean(values) {
  const known = values.filter(value => int(value) !== null);
  return known.length ? Math.round(knownSum(known) / known.length) : null;
}

export const phases = ['Queue', 'Connect', 'Source sync', 'Environment', 'Execution', 'Export', 'Other'];

// Connection is inside queue_ms. AWS startup, network tests and Dagger
// initialization overlap admission and must never be added to wall time.
export function breakdown(timing) {
  const queue = int(timing.queue_ms);
  const connect = int(timing.connection_ms);
  const split = queue !== null && connect !== null && queue >= connect;
  const values = [split ? queue - connect : queue, split ? connect : null,
    int(timing.source_sync_ms), int(timing.environment_ms), int(timing.execution_request_ms), int(timing.export_ms)];
  const measured = knownSum(values);
  const total = int(timing.total_ms);
  values.push(total !== null && measured !== null && total >= measured ? total - measured : null);
  return values;
}

function difference(end, start) {
  return int(start) !== null && int(end) !== null && end >= start ? end - start : null;
}

function workerSamples(worker, key, from, to) {
  if (difference(to, from) === null) return [];
  return records(worker?.[key]?.points).filter(p => int(p.at_ms) !== null && p.at_ms >= from && p.at_ms <= to
    && Number.isFinite(p.value) && p.value >= 0 && p.value <= 100).sort((a, b) => a.at_ms - b.at_ms);
}

export function recentJobs(controllers, day) {
  return controllers.flatMap(controller => {
    const workers = new Map(workerModels(controller).map(w => [w.id, w]));
    const snapshot = controller.snapshot;
    const jobs = snapshot?.jobs;
    if (jobs?.from_ms !== day.from || jobs?.to_ms !== day.to) return [];
    return records(jobs.recent).map(job => {
      const attempts = records(job.attempts).filter(a => a.timing && typeof a.timing === 'object');
      const end = int(job.finished_ms) ?? int(snapshot.observed_at_ms);
      const elapsed = difference(end, job.submitted_ms);
      const firstWait = difference(job.started_ms, job.submitted_ms);
      const finished = int(job.finished_ms) !== null;
      const worker = workers.get(job.worker);
      // A retried job may have moved between hosts. Do not correlate a
      // single worker's samples across multiple attempts.
      const single = attempts.length === 0 || attempts.length === 1 && attempts[0].number === 1
        && (!attempts[0].worker || attempts[0].worker === job.worker);
      const samples = ['cpu', 'memory'].map(key => single ? workerSamples(worker, key, job.started_ms, end) : []);
      const operation = typeof job.operation === 'string' && job.operation || 'Other';
      return {job, controller, attempts, operation, end, elapsed, finished, samples, worker,
        key: JSON.stringify([snapshot.controller_id || controller.index, job.id]),
        activity: int(job.finished_ms) ?? int(job.started_ms) ?? int(job.submitted_ms) ?? 0,
        wait: firstWait ?? (['queued', 'scheduling'].includes(job.status) ? elapsed : int(attempts[0]?.timing.queue_ms)),
        execution: knownSum(attempts.map(a => int(a.timing.execution_request_ms)))};
    });
  }).sort((a, b) => b.activity - a.activity || b.job.id - a.job.id);
}

export function cacheStats(timings) {
  const blobs = timings.filter(t => int(t.source_blob_hits) !== null && int(t.source_blob_misses) !== null);
  const hits = knownSum(blobs.map(t => t.source_blob_hits));
  const misses = knownSum(blobs.map(t => t.source_blob_misses));
  return {hits, misses, rate: hits + misses > 0 ? hits / (hits + misses) : null,
    reused: knownSum(blobs.map(t => int(t.source_blob_reused_bytes))),
    downloaded: knownSum(timings.map(t => int(t.source_downloaded_bytes))),
    uploaded: knownSum(timings.map(t => int(t.source_uploaded_bytes))),
    mirrors: timings.filter(t => t.source_file_cache === true).length,
    fresh: timings.filter(t => t.forced_execution === true).length};
}

// Session setup and the subsequent checks are sequential inside connection.
// AWS startup may overlap both and must be shown independently.
export function connectionParts(timing) {
  const setup = int(timing.dagger_session_ms);
  const checks = int(timing.network_checks_ms);
  if (setup === null && checks === null) return [];
  const connection = int(timing.connection_ms);
  const measured = (setup ?? 0) + (checks ?? 0);
  return [setup, checks, connection !== null && connection >= measured ? connection - measured : null];
}

export function replayStatus(timing) {
  if (timing.forced_execution === true) return 'Bypassed · forced run';
  return 'Hit or miss unreported';
}

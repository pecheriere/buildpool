use super::{Market, ProviderWorker, now, stale};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) const HISTORY_MS: i64 = 31 * 24 * 60 * 60 * 1_000;
const MS_PER_HOUR: u128 = 3_600_000;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Usage {
    pub(super) worker: String,
    pub(super) instance_type: Option<String>,
    pub(super) region: Option<String>,
    pub(super) availability_zone: Option<String>,
    pub(super) market: Option<Market>,
    spans: Vec<Span>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Span {
    from_ms: i64,
    to_ms: i64,
    rate: UsageRate,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(super) enum UsageRate {
    Off,
    Running(Option<u64>),
}

#[derive(Serialize)]
pub(crate) struct CostView {
    currency: &'static str,
    hourly_micro_usd: Option<u64>,
    accrued_micro_usd: Option<u64>,
    priced_ms: i64,
    running_ms: i64,
    coverage_ms: i64,
    observed_ms: Option<i64>,
    price_observed_ms: Option<i64>,
}

impl Usage {
    fn add(&mut self, from_ms: i64, to_ms: i64, rate: UsageRate) {
        if let Some(span) = self.spans.last_mut()
            && span.to_ms == from_ms
            && span.rate == rate
        {
            span.to_ms = to_ms;
        } else {
            self.spans.push(Span {
                from_ms,
                to_ms,
                rate,
            });
        }
    }

    pub(super) fn prune(&mut self, cutoff_ms: i64) -> bool {
        self.spans.retain(|span| span.to_ms > cutoff_ms);
        if let Some(first) = self.spans.first_mut() {
            first.from_ms = first.from_ms.max(cutoff_ms);
        }
        !self.spans.is_empty()
    }

    pub(super) fn intersects(&self, from_ms: i64, to_ms: i64) -> bool {
        self.spans
            .iter()
            .any(|span| span.to_ms > from_ms && span.from_ms < to_ms)
    }
}

pub(super) fn record(
    usage: &mut BTreeMap<String, Usage>,
    previous: &ProviderWorker,
    current: &ProviderWorker,
) {
    let Some(id) = previous.physical_id.as_ref() else {
        return;
    };
    if current.physical_id.as_ref() != Some(id)
        || current.observed_ms <= previous.observed_ms
        || stale(previous.observed_ms, current.observed_ms)
    {
        return;
    }
    let rate = match previous.lifecycle.as_str() {
        "running" => UsageRate::Running(previous.rate.map(|rate| rate.micro_usd)),
        "stopped" | "stopping" | "terminated" | "shutting-down" | "pending" => UsageRate::Off,
        _ => return,
    };
    usage
        .entry(id.clone())
        .or_insert_with(|| Usage {
            worker: previous.worker.clone(),
            instance_type: previous.instance_type.clone(),
            region: previous.region.clone(),
            availability_zone: previous.availability_zone.clone(),
            market: previous.market,
            spans: Vec::new(),
        })
        .add(previous.observed_ms, current.observed_ms, rate);
}

pub(super) fn view(
    history: Option<&Usage>,
    worker: Option<&ProviderWorker>,
    from_ms: i64,
    to_ms: i64,
) -> CostView {
    let mut accrued = 0_u128;
    let mut coverage_ms = 0_i64;
    let mut running_ms = 0_i64;
    let mut priced_ms = 0_i64;
    let mut observed_ms = None;
    for span in history.into_iter().flat_map(|usage| &usage.spans) {
        let end = span.to_ms.min(to_ms);
        let duration = end.saturating_sub(span.from_ms.max(from_ms));
        if duration <= 0 {
            continue;
        }
        coverage_ms = coverage_ms.saturating_add(duration);
        observed_ms = Some(end);
        if let UsageRate::Running(rate) = span.rate {
            running_ms = running_ms.saturating_add(duration);
            if let Some(rate) = rate {
                priced_ms = priced_ms.saturating_add(duration);
                if let Ok(duration) = u128::try_from(duration) {
                    accrued = accrued.saturating_add(duration.saturating_mul(u128::from(rate)));
                }
            }
        }
    }
    let current = worker.filter(|worker| !stale(worker.observed_ms, now()));
    let hourly_micro_usd = current.and_then(|worker| match worker.lifecycle.as_str() {
        "running" => worker.rate.map(|rate| rate.micro_usd),
        "stopped" | "stopping" | "terminated" | "shutting-down" | "pending" => Some(0),
        _ => None,
    });
    CostView {
        currency: "USD",
        hourly_micro_usd,
        accrued_micro_usd: (priced_ms > 0 || (running_ms == 0 && coverage_ms > 0))
            .then(|| u64::try_from(accrued / MS_PER_HOUR).ok())
            .flatten(),
        priced_ms,
        running_ms,
        coverage_ms,
        observed_ms: current.map(|worker| worker.observed_ms).or(observed_ms),
        price_observed_ms: current.and_then(|worker| worker.rate.map(|rate| rate.observed_ms)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_spend_to_the_window_and_keeps_unpriced_time() {
        let mut history = Usage {
            worker: "ec2-test".into(),
            instance_type: None,
            region: None,
            availability_zone: None,
            market: None,
            spans: Vec::new(),
        };
        history.add(0, 3_600_000, UsageRate::Running(Some(800_000)));
        history.add(3_600_000, 7_200_000, UsageRate::Running(None));
        history.add(7_200_000, 10_800_000, UsageRate::Off);

        let partial = view(Some(&history), None, 1_800_000, 12_000_000);
        assert_eq!(partial.accrued_micro_usd, Some(400_000));
        assert_eq!(partial.priced_ms, 1_800_000);
        assert_eq!(partial.running_ms, 5_400_000);
        assert_eq!(partial.coverage_ms, 9_000_000);
        assert_eq!(
            view(Some(&history), None, 3_600_000, 7_200_000).accrued_micro_usd,
            None
        );
        assert_eq!(
            view(Some(&history), None, 7_200_000, 10_800_000).accrued_micro_usd,
            Some(0)
        );
        assert_eq!(
            view(Some(&history), None, 10_800_000, 12_000_000).accrued_micro_usd,
            None
        );
    }
}

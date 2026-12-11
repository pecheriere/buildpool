use aws_sdk_ec2::primitives::{DateTime, DateTimeFormat};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Point {
    pub(super) at_ms: i64,
    pub(super) value: f64,
}

#[derive(Default)]
pub(super) struct Samples {
    period_ms: i64,
    points: BTreeMap<i64, f64>,
}

#[derive(Serialize)]
pub(crate) struct MetricView {
    current: Option<f64>,
    average: Option<f64>,
    p95: Option<f64>,
    samples: usize,
    expected_samples: Option<i64>,
    observed_ms: Option<i64>,
    points: Vec<Point>,
}

impl Samples {
    pub(super) fn insert(&mut self, series: Series) {
        self.period_ms = series.period_ms;
        self.points
            .extend(series.points.into_iter().filter_map(|point| {
                (0.0..=100.0)
                    .contains(&point.value)
                    .then_some((point.at_ms, point.value))
            }));
    }

    pub(super) fn prune(&mut self, cutoff: i64) -> bool {
        while self
            .points
            .first_key_value()
            .is_some_and(|(at, _)| *at < cutoff)
        {
            self.points.pop_first();
        }
        !self.points.is_empty()
    }

    pub(super) fn view(&self, from_ms: i64, to_ms: i64, now_ms: i64, active: bool) -> MetricView {
        let points: Vec<_> = self
            .points
            .range(from_ms..to_ms)
            .map(|(&at_ms, &value)| Point { at_ms, value })
            .collect();
        let mut values: Vec<_> = points.iter().map(|point| point.value).collect();
        values.sort_unstable_by(f64::total_cmp);
        let count = values.len();
        let average = u32::try_from(count)
            .ok()
            .filter(|&count| count > 0)
            .map(|count| values.iter().sum::<f64>() / f64::from(count));
        let latest = self.points.last_key_value();
        let fresh = self.period_ms.saturating_mul(3).max(120_000);
        MetricView {
            current: latest
                .filter(|(time, _)| active && now_ms.saturating_sub(**time) <= fresh)
                .map(|(_, value)| *value),
            average,
            p95: values
                .get(count.saturating_mul(95).div_ceil(100).saturating_sub(1))
                .copied(),
            samples: count,
            expected_samples: (self.period_ms > 0).then(|| {
                let elapsed = to_ms.min(now_ms).saturating_sub(from_ms).max(0);
                elapsed.saturating_add(self.period_ms - 1) / self.period_ms
            }),
            observed_ms: latest.map(|(time, _)| *time),
            points: chart_points(points),
        }
    }
}

fn chart_points(points: Vec<Point>) -> Vec<Point> {
    if points.len() <= 360 {
        return points;
    }
    points
        .chunks(points.len().div_ceil(360))
        .filter_map(|bucket| {
            let last = bucket.last()?;
            let count = u32::try_from(bucket.len()).ok()?;
            Some(Point {
                at_ms: last.at_ms,
                value: bucket.iter().map(|point| point.value).sum::<f64>() / f64::from(count),
            })
        })
        .collect()
}

pub(super) struct Series {
    pub(super) period_ms: i64,
    pub(super) points: Vec<Point>,
}

pub(super) fn parse_timestamp(value: &str) -> Option<i64> {
    let normalized;
    let value = if let Some(utc) = value.strip_suffix("+00:00") {
        normalized = format!("{utc}Z");
        &normalized
    } else {
        value
    };
    DateTime::from_str(value, DateTimeFormat::DateTime)
        .ok()?
        .to_millis()
        .ok()
}

pub(super) fn timestamp(value: i64) -> anyhow::Result<String> {
    Ok(DateTime::from_millis(value).fmt(DateTimeFormat::DateTime)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_sample_gaps_and_uses_the_nearest_rank_percentile() {
        let mut samples = Samples::default();
        let points = vec![
            Point {
                at_ms: 60_000,
                value: 20.0,
            },
            Point {
                at_ms: 180_000,
                value: 80.0,
            },
            Point {
                at_ms: 200_000,
                value: 101.0,
            },
            Point {
                at_ms: 300_000,
                value: 60.0,
            },
        ];
        samples.insert(Series {
            period_ms: 60_000,
            points,
        });

        let range = samples.view(0, 300_000, 600_000, true);
        assert_eq!(range.samples, 2);
        assert_eq!(range.expected_samples, Some(5));
        assert_eq!(range.average, Some(50.0));
        assert_eq!(range.p95, Some(80.0));
        assert_eq!(range.current, None);
        assert_eq!(range.observed_ms, Some(300_000));
    }
}

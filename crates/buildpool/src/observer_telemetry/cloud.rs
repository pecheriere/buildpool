mod queries;

use super::{AwsInventory, AwsPoll, Observation, ProviderWorker, Rate, now};
use crate::{AwsConfig, Market, Provider, SlotResources, aws::Aws, config::instance_id};
use anyhow::Result;
use aws_sdk_ec2::types::{Filter, Instance};
use futures::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};

const METRICS_POLL_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

pub(super) struct Cloud {
    aws: Aws,
    config: AwsConfig,
    group_members: BTreeMap<String, BTreeSet<String>>,
    rate_cache: BTreeMap<PriceKey, (i64, Option<Rate>)>,
    metrics_seen: BTreeSet<String>,
    metrics_polled_ms: i64,
}

struct Configured {
    platform: String,
    slots: u16,
    resources: Option<SlotResources>,
    provider_ready: Option<bool>,
}

#[derive(Default)]
struct Coverage {
    observed: bool,
    incomplete: bool,
    unconfirmed: BTreeSet<String>,
}

struct Ec2Worker {
    worker: ProviderWorker,
    instance_id: String,
    price_key: Option<PriceKey>,
    cpu_period: u16,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PriceKey {
    OnDemand(String),
    Spot { instance_type: String, zone: String },
}

impl Cloud {
    pub(super) async fn new(config: AwsConfig) -> Self {
        let aws = Aws::connect(&config).await;
        Self {
            aws,
            config,
            group_members: BTreeMap::new(),
            rate_cache: BTreeMap::new(),
            metrics_seen: BTreeSet::new(),
            metrics_polled_ms: 0,
        }
    }

    pub(super) fn config(&self) -> &AwsConfig {
        &self.config
    }

    async fn configured(&mut self) -> (BTreeMap<String, Configured>, Coverage) {
        let mut configured: BTreeMap<_, _> = self
            .config
            .instances
            .iter()
            .map(|instance| {
                (
                    instance.instance_id.clone(),
                    Configured {
                        platform: instance.platform.clone(),
                        slots: instance.slots.get(),
                        resources: instance.slot_resources,
                        provider_ready: None,
                    },
                )
            })
            .collect();
        let aws = &self.aws;
        let groups = stream::iter(&self.config.fleets)
            .map(|fleet| async move { (fleet, aws.group(&fleet.group).await) })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
        let mut coverage = Coverage::default();
        for (fleet, group) in groups {
            let Ok(group) = group else {
                coverage.incomplete = true;
                if let Some(previous) = self.group_members.get(&fleet.group) {
                    coverage.unconfirmed.extend(previous.iter().cloned());
                }
                continue;
            };
            coverage.observed = true;
            self.group_members.insert(
                fleet.group.clone(),
                group
                    .members
                    .iter()
                    .map(|member| member.id.clone())
                    .collect(),
            );
            configured.extend(group.members.into_iter().map(|member| {
                (
                    member.id,
                    Configured {
                        platform: fleet.platform.clone(),
                        slots: fleet.slots_per_instance.get(),
                        resources: fleet.slot_resources,
                        provider_ready: Some(member.in_service),
                    },
                )
            }));
        }
        (configured, coverage)
    }

    async fn inventory(&mut self) -> (Vec<Ec2Worker>, Coverage, i64) {
        let (configured, mut coverage) = self.configured().await;
        let ids: Vec<_> = configured.keys().collect();
        let aws = &self.aws;
        let batches = stream::iter(ids.chunks(100))
            .map(|batch| async move {
                let pages = aws
                    .ec2()
                    .describe_instances()
                    .filters(
                        Filter::builder()
                            .name("instance-id")
                            .set_values(Some(batch.iter().map(|id| (*id).clone()).collect()))
                            .build(),
                    )
                    .into_paginator()
                    .send()
                    .collect::<Result<Vec<_>, _>>()
                    .await;
                (batch, pages)
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;

        let observed_ms = now();
        let mut workers = Vec::new();
        for (batch, pages) in batches {
            let Ok(pages) = pages else {
                coverage.incomplete = true;
                coverage
                    .unconfirmed
                    .extend(batch.iter().map(|id| (*id).clone()));
                continue;
            };
            coverage.observed = true;
            for id in batch {
                coverage.unconfirmed.remove(id.as_str());
            }
            for page in pages {
                for reservation in page.reservations() {
                    for instance in reservation.instances() {
                        if let Some(id) = instance.instance_id().filter(|id| instance_id(id))
                            && let Some(settings) = configured.get(id)
                        {
                            workers.push(observe(
                                instance,
                                settings,
                                reservation.owner_id(),
                                &self.config.region,
                                id,
                                observed_ms,
                            ));
                        }
                    }
                }
            }
        }
        (workers, coverage, observed_ms)
    }

    pub(super) async fn poll(&mut self) -> AwsPoll {
        let (workers, coverage, inventory_ms) = self.inventory().await;
        let at_ms = now();
        let wanted: BTreeSet<_> = workers
            .iter()
            .filter_map(|worker| worker.price_key.as_ref())
            .collect();
        let missing: Vec<_> = wanted
            .into_iter()
            .filter(|&key| {
                self.rate_cache
                    .get(key)
                    .is_none_or(|&(observed_ms, result)| {
                        at_ms.saturating_sub(observed_ms) >= key.refresh_ms(result)
                    })
            })
            .cloned()
            .collect();
        let prices = stream::iter(missing)
            .map(|key| {
                let aws = &self.aws;
                let config = &self.config;
                async move {
                    let rate = queries::price(aws, config, &key, at_ms)
                        .await
                        .ok()
                        .flatten();
                    (key, rate)
                }
            })
            .buffer_unordered(6)
            .collect::<Vec<_>>();
        let due = at_ms.saturating_sub(self.metrics_polled_ms) >= METRICS_POLL_MS;
        let query_metrics = async {
            if due {
                queries::metrics(&self.config, &workers, &self.metrics_seen, at_ms).await
            } else {
                BTreeMap::new()
            }
        };
        let (prices, mut metrics) = tokio::join!(prices, query_metrics);
        for (key, rate) in prices {
            self.rate_cache.insert(key, (at_ms, rate));
        }
        self.rate_cache
            .retain(|_, (at, _)| at_ms.saturating_sub(*at) <= DAY_MS);
        if due {
            self.metrics_polled_ms = at_ms;
            let active: BTreeSet<_> = workers
                .iter()
                .map(|worker| worker.instance_id.as_str())
                .collect();
            self.metrics_seen.retain(|id| active.contains(id.as_str()));
            self.metrics_seen.extend(metrics.keys().cloned());
        }
        let observations = workers
            .into_iter()
            .map(|mut worker| {
                worker.worker.rate = worker
                    .price_key
                    .as_ref()
                    .and_then(|key| self.rate_cache.get(key))
                    .and_then(|(_, rate)| *rate);
                let (cpu, memory) = metrics.remove(&worker.instance_id).unwrap_or_default();
                Observation {
                    worker: worker.worker,
                    cpu,
                    memory,
                }
            })
            .collect();
        AwsPoll {
            inventory: AwsInventory {
                configured: Some(true),
                observed_ms: (coverage.observed || !coverage.incomplete).then_some(inventory_ms),
                complete: !coverage.incomplete,
            },
            observations,
            unconfirmed: coverage
                .unconfirmed
                .into_iter()
                .map(|id| format!("ec2-{id}"))
                .collect(),
        }
    }
}

fn observe(
    instance: &Instance,
    configured: &Configured,
    owner: Option<&str>,
    region: &str,
    id: &str,
    observed_ms: i64,
) -> Ec2Worker {
    let lifecycle = instance
        .state()
        .and_then(|state| state.name())
        .map_or("unknown", |state| state.as_str());
    let market = match instance
        .instance_lifecycle()
        .map(|lifecycle| lifecycle.as_str())
    {
        None => Some(Market::OnDemand),
        Some("spot") => Some(Market::Spot),
        _ => None,
    };
    let zone = instance
        .placement()
        .and_then(|placement| placement.availability_zone());
    let instance_type = instance.instance_type().map(|kind| kind.as_str());
    let price_key = if lifecycle == "running"
        && instance.platform_details() == Some("Linux/UNIX")
        && instance
            .placement()
            .and_then(|placement| placement.tenancy())
            .is_some_and(|tenancy| tenancy.as_str() == "default")
    {
        instance_type.and_then(|kind| match market {
            Some(Market::OnDemand) => Some(PriceKey::OnDemand(kind.to_owned())),
            Some(Market::Spot) => Some(PriceKey::Spot {
                instance_type: kind.to_owned(),
                zone: zone?.to_owned(),
            }),
            None => None,
        })
    } else {
        None
    };
    let detailed = instance
        .monitoring()
        .and_then(|monitoring| monitoring.state())
        .is_some_and(|state| state.as_str() == "enabled");
    Ec2Worker {
        worker: ProviderWorker {
            worker: format!("ec2-{id}"),
            physical_id: Some(match owner {
                Some(account) => format!("ec2:{account}:{region}:{id}"),
                None => format!("ec2:{region}:{id}"),
            }),
            provider: Provider::Aws,
            platform: configured.platform.clone(),
            instance_type: instance_type.map(str::to_owned),
            region: Some(region.to_owned()),
            availability_zone: zone.map(str::to_owned),
            market,
            lifecycle: lifecycle.to_owned(),
            provider_ready: configured.provider_ready,
            observed_ms,
            slots: configured.slots,
            vcpu_per_slot: configured.resources.map(|resource| resource.cpus.get()),
            memory_mib_per_slot: configured
                .resources
                .map(|resource| resource.memory_mib.get()),
            rate: None,
        },
        instance_id: id.to_owned(),
        price_key,
        cpu_period: if detailed { 60 } else { 300 },
    }
}

impl PriceKey {
    fn refresh_ms(&self, result: Option<Rate>) -> i64 {
        match (self, result) {
            (_, None) => 300_000,
            (Self::OnDemand(_), Some(_)) => DAY_MS,
            (Self::Spot { .. }, Some(_)) => 300_000,
        }
    }
}

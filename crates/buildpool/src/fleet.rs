use crate::{
    Market, Provider, Worker,
    aws::{Aws, Group, InstanceState},
    config::{AwsConfig, AwsFleet, AwsInstance},
    queue::{Request, now_ms, pending},
    slots::Slots,
};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::Duration};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Candidate {
    pub worker: Worker,
    pub target: Option<Target>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Target {
    pub id: String,
    pub market: Market,
    pub port: u16,
    pub capacity_requested_ms: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Inventory {
    pub refreshed_ms: u64,
    pub candidates: Vec<Candidate>,
}

pub(crate) fn supports(config: &AwsConfig, request: &Request) -> bool {
    request.needs_aws()
        && (config
            .instances
            .iter()
            .any(|item| item.platform == request.platform)
            || config.fleets.iter().any(|fleet| {
                fleet.platform == request.platform
                    && (fleet.market == Market::OnDemand || request.spot)
            }))
}

struct AwsView<'a> {
    instances: Vec<(&'a AwsInstance, InstanceState)>,
    fleets: Vec<(&'a AwsFleet, Group)>,
}

async fn inspect<'a>(config: &'a AwsConfig, aws: &Aws) -> Result<AwsView<'a>> {
    let instances = stream::iter(&config.instances)
        .map(|instance| async move {
            Ok::<_, anyhow::Error>((instance, aws.state(&instance.instance_id).await?))
        })
        .buffered(8)
        .collect::<Vec<_>>();
    let fleets = stream::iter(&config.fleets)
        .map(|fleet| async move { Ok::<_, anyhow::Error>((fleet, aws.group(&fleet.group).await?)) })
        .buffered(8)
        .collect::<Vec<_>>();
    let (instances, fleets) = tokio::join!(instances, fleets);
    Ok(AwsView {
        instances: instances.into_iter().collect::<Result<_, _>>()?,
        fleets: fleets.into_iter().collect::<Result<_, _>>()?,
    })
}

fn instance_worker(instance: &AwsInstance) -> Worker {
    Worker {
        name: format!("ec2-{}", instance.instance_id),
        provider: Provider::Aws,
        platform: instance.platform.clone(),
        slots: instance.slots,
        engine: None,
    }
}

fn fleet_worker(fleet: &AwsFleet, id: &str) -> Worker {
    Worker {
        name: format!("ec2-{id}"),
        provider: Provider::Aws,
        platform: fleet.platform.clone(),
        slots: fleet.slots_per_instance,
        engine: None,
    }
}

fn candidate(
    worker: Worker,
    id: &str,
    market: Market,
    port: u16,
    slots: &Slots,
    owner: &str,
) -> Option<Candidate> {
    (!slots.is_draining(&worker.name)).then(|| Candidate {
        worker,
        target: Some(Target {
            id: id.into(),
            market,
            port,
            capacity_requested_ms: capacity_requested(slots.directory(), owner),
        }),
    })
}

fn capacity_requested(root: &Path, name: &str) -> Option<u64> {
    fs::read_to_string(root.join(format!("capacity-{name}")))
        .ok()?
        .parse()
        .ok()
}

fn record_capacity_requested(root: &Path, name: &str, when: u64) -> Result<()> {
    fs::write(root.join(format!("capacity-{name}")), when.to_string())?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Capacity {
    desired: u32,
    ready: u32,
    busy_slots: u32,
    draining_slots: u32,
    slots: u32,
    floor: u32,
    ceiling: u32,
}

impl Capacity {
    fn ready_available(self) -> u32 {
        self.ready
            .saturating_mul(self.slots)
            .saturating_sub(self.busy_slots)
    }

    fn available(self) -> u32 {
        self.desired
            .max(self.ready)
            .saturating_mul(self.slots)
            .saturating_sub(self.busy_slots.saturating_add(self.draining_slots))
    }

    fn scale_target(self, waiting: u32, oldest: u64, scale_after_seconds: u64) -> u32 {
        if waiting > 0 && self.desired == 0 {
            return 1.max(self.floor).min(self.ceiling);
        }
        if waiting > self.available() && oldest >= scale_after_seconds {
            return self
                .desired
                .max(self.ready)
                .saturating_add((waiting - self.available()).div_ceil(self.slots))
                .min(self.ceiling)
                .max(self.desired);
        }
        self.desired
    }
}

#[derive(Default)]
struct Demand {
    count: u32,
    oldest: u64,
}

impl Demand {
    fn add(&mut self, request: &Request) {
        self.count = self.count.saturating_add(1);
        self.oldest = self.oldest.max(request.age_seconds());
    }
}

fn assign(
    requests: &[Request],
    view: &AwsView<'_>,
    capacities: &[Capacity],
) -> (Vec<Demand>, Vec<Demand>) {
    let mut instances: Vec<Demand> = view.instances.iter().map(|_| Demand::default()).collect();
    let mut fleets: Vec<Demand> = view.fleets.iter().map(|_| Demand::default()).collect();
    for request in requests {
        let group_choices: Vec<usize> = view
            .fleets
            .iter()
            .enumerate()
            .filter(|(_, (fleet, _))| {
                fleet.platform == request.platform && fleet.market == Market::Spot && request.spot
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(index) = group_choices
            .iter()
            .copied()
            .find(|&i| fleets[i].count < capacities[i].ready_available())
        {
            fleets[index].add(request);
            continue;
        }
        let fleet_options = view
            .fleets
            .iter()
            .enumerate()
            .filter(|(i, (fleet, _))| {
                fleet.market == Market::OnDemand
                    && fleet.platform == request.platform
                    && (group_choices.is_empty()
                        || fleet
                            .fallback_after_seconds
                            .is_some_and(|delay| request.age_seconds() >= delay))
                    && capacities[*i].ceiling > 0
            })
            .map(|(i, _)| i);
        let on_demand: Vec<usize> = fleet_options.collect();
        if on_demand.is_empty()
            && let Some(i) = group_choices
                .iter()
                .copied()
                .find(|&i| fleets[i].count < capacities[i].available())
        {
            fleets[i].add(request);
            continue;
        }
        let standalone = view
            .instances
            .iter()
            .enumerate()
            .find(|(i, (instance, state))| {
                instance.platform == request.platform
                    && group_choices.is_empty()
                    && *state != InstanceState::Gone
                    && instances[*i].count < u32::from(instance.slots.get())
            })
            .map(|(i, _)| i);
        let fleet = on_demand
            .iter()
            .copied()
            .find(|&i| fleets[i].count < capacities[i].available());
        if let Some(i) = fleet {
            fleets[i].add(request);
        } else if let Some(i) = standalone {
            instances[i].add(request);
        } else if let Some(i) = on_demand
            .into_iter()
            .chain(group_choices)
            .find(|&i| capacities[i].desired < capacities[i].ceiling)
        {
            fleets[i].add(request);
        }
    }
    (instances, fleets)
}

pub(crate) async fn refresh(config: &AwsConfig, aws: &Aws, slots: &Slots) -> Result<Inventory> {
    let path = slots.directory().join("aws-inventory.json");
    let cached = || -> Inventory {
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    let inventory = cached();
    if now_ms().saturating_sub(inventory.refreshed_ms) < 2_000 {
        return Ok(inventory);
    }
    let Some(_guard) = slots.exclusive("aws-controller")? else {
        return Ok(
            if now_ms().saturating_sub(inventory.refreshed_ms) <= 20_000 {
                inventory
            } else {
                Inventory::default()
            },
        );
    };
    let inventory = cached();
    if now_ms().saturating_sub(inventory.refreshed_ms) < 2_000 {
        return Ok(inventory);
    }

    let view = inspect(config, aws).await?;
    if let Some(queue) = &config.interruption_queue {
        aws.notices(queue, |id| slots.mark_draining(&format!("ec2-{id}")))
            .await?;
    }
    let requests = pending(slots.directory())?;
    let capacities = view
        .fleets
        .iter()
        .map(|(fleet, group)| {
            ensure!(
                u32::from(fleet.max_instances.get()) >= group.min,
                "{} has an AWS minimum above max_instances",
                fleet.group
            );
            let mut ready = 0;
            let mut busy_slots = 0;
            let mut draining_slots = 0;
            for member in group.members.iter().filter(|member| member.in_service) {
                let worker = fleet_worker(fleet, &member.id);
                if slots.is_draining(&worker.name) {
                    draining_slots += u32::from(fleet.slots_per_instance.get());
                } else {
                    ready += 1;
                    busy_slots += slots.occupied(&worker)?;
                }
            }
            Ok::<_, anyhow::Error>(Capacity {
                desired: group.desired,
                ready,
                busy_slots,
                draining_slots,
                slots: u32::from(fleet.slots_per_instance.get()),
                floor: group.min,
                ceiling: group.max.min(u32::from(fleet.max_instances.get())),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let (instance_demand, fleet_demand) = assign(&requests, &view, &capacities);

    let mut candidates = Vec::new();
    for ((instance, state), demand) in view.instances.iter().zip(instance_demand) {
        let worker = instance_worker(instance);
        if *state == InstanceState::Stopped && demand.count > 0 {
            let Some(_gate) = slots.exclusive(&worker.name)? else {
                continue;
            };
            slots.clear_draining(&worker.name)?;
            slots.reset_idle(&worker.name)?;
            let requested = now_ms();
            aws.start(&instance.instance_id).await?;
            record_capacity_requested(slots.directory(), &instance.name, requested)?;
        } else if *state == InstanceState::Running {
            if retire_idle(slots, &worker, instance.idle_seconds, &requests)? {
                aws.stop(&instance.instance_id).await?;
                continue;
            }
            candidates.extend(candidate(
                worker,
                &instance.instance_id,
                Market::OnDemand,
                instance.port.get(),
                slots,
                &instance.name,
            ));
        }
    }
    for (i, (fleet, group)) in view.fleets.iter().enumerate() {
        let demand = &fleet_demand[i];
        let desired =
            capacities[i].scale_target(demand.count, demand.oldest, fleet.scale_after_seconds);
        let scaling_out = desired > group.desired;
        if scaling_out {
            let requested = now_ms();
            aws.resize(&fleet.group, desired).await?;
            record_capacity_requested(slots.directory(), &fleet.name, requested)?;
        }
        let mut removed = false;
        for member in group.members.iter().filter(|member| member.in_service) {
            let worker = fleet_worker(fleet, &member.id);
            if !scaling_out
                && !removed
                && group.desired > group.min
                && retire_idle(slots, &worker, fleet.idle_seconds, &requests)?
            {
                aws.retire(&member.id).await?;
                removed = true;
                continue;
            }
            candidates.extend(candidate(
                worker,
                &member.id,
                fleet.market,
                fleet.port.get(),
                slots,
                &fleet.name,
            ));
        }
    }

    let inventory = Inventory {
        refreshed_ms: now_ms(),
        candidates,
    };
    let mut temporary = tempfile::NamedTempFile::new_in(slots.directory())?;
    serde_json::to_writer(temporary.as_file_mut(), &inventory)?;
    temporary.persist(path)?;
    Ok(inventory)
}

fn retire_idle(
    slots: &Slots,
    worker: &Worker,
    idle: Option<u64>,
    requests: &[Request],
) -> Result<bool> {
    let Some(seconds) = idle else {
        return Ok(false);
    };
    let Some(_gate) = slots.exclusive(&worker.name)? else {
        return Ok(false);
    };
    if slots.is_draining(&worker.name) {
        return Ok(slots.is_retiring(&worker.name));
    }
    if requests
        .iter()
        .any(|request| request.platform == worker.platform)
        || pending(slots.directory())?
            .iter()
            .any(|request| request.platform == worker.platform)
    {
        slots.reset_idle(&worker.name)?;
        return Ok(false);
    }
    if slots.idle_for(&worker.name)? < Duration::from_secs(seconds) {
        return Ok(false);
    }
    // The marker survives the gate until provider inventory reflects the stop.
    slots
        .mark_retiring(&worker.name)
        .context("marking the idle worker as draining")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_one_worker_from_zero_and_accounts_for_pending_slots() {
        let empty = Capacity {
            desired: 0,
            ready: 0,
            busy_slots: 0,
            draining_slots: 0,
            slots: 8,
            floor: 0,
            ceiling: 4,
        };
        assert_eq!(empty.scale_target(16, 0, 20), 1);
        let starting = Capacity {
            desired: 1,
            ..empty
        };
        assert_eq!(starting.scale_target(8, 25, 20), 1);
        assert_eq!(starting.scale_target(9, 10, 20), 1);
        assert_eq!(starting.scale_target(9, 25, 20), 2);
        assert_eq!(starting.scale_target(1000, 25, 20), 4);
    }
}

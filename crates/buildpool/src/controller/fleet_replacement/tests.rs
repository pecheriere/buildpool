use crate::{
    aws::{Group, LaunchTemplate, Member},
    controller::{
        Database, WorkerRuntimeObservation, WorkerRuntimeOutcome, WorkerRuntimePlan,
        fleet_runtime::FleetRuntimePlan,
    },
    fleet::RECONCILE_GATE,
};
use std::num::NonZeroU32;

const GROUP: &str = "codex-test-fleet";
const OLD: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const FIRST: &str = "i-00000001";
const SECOND: &str = "i-00000002";
const SPARE: &str = "i-00000003";
const OTHER_SPARE: &str = "i-00000004";
const CONFIG: &str = r#"
default_platform = "linux/amd64"
[[workers]]
name = "local"
provider = "mac"
platform = "linux/amd64"
slots = 1
"#;

fn member(id: &str, version: &str) -> Member {
    Member {
        id: id.into(),
        in_service: true,
        launch_template: Some(LaunchTemplate {
            id: "lt-12345678".into(),
            version: version.into(),
        }),
    }
}

fn group() -> Group {
    Group {
        desired: 3,
        min: 1,
        max: 3,
        members: vec![member(FIRST, "1"), member(SECOND, "1"), member(SPARE, "2")],
        counts_instances: true,
    }
}

fn transition(database: &Database, actual: &Group) -> NonZeroU32 {
    let generation = NonZeroU32::new(2).unwrap();
    let current = FleetRuntimePlan {
        current_runtime_sha256: OLD.into(),
        candidate_runtime_sha256: None,
    };
    assert!(
        database
            .start_fleet_runtime(GROUP, NonZeroU32::MIN, &current, &actual.members)
            .unwrap()
            .is_some()
    );
    let next = FleetRuntimePlan {
        current_runtime_sha256: OLD.into(),
        candidate_runtime_sha256: Some(NEW.into()),
    };
    assert!(
        database
            .start_fleet_runtime(GROUP, generation, &next, &actual.members)
            .unwrap()
            .is_some()
    );
    generation
}

fn prove(database: &Database, generation: NonZeroU32, member: &Member, digest: &str) {
    assert!(
        database
            .approve_fleet_member(
                GROUP,
                generation,
                member,
                member.launch_template.as_ref().unwrap(),
                digest,
            )
            .unwrap()
    );
}

fn drain(database: &Database, generation: NonZeroU32, instance: &str) {
    let plan = WorkerRuntimePlan {
        previous_runtime_sha256: OLD.into(),
        expected_runtime_sha256: NEW.into(),
    };
    assert!(
        database
            .begin_worker_runtime_rollout(&format!("ec2-{instance}"), generation, &plan, 10,)
            .unwrap()
            .is_some()
    );
}

#[test]
fn capacity_reservation_holds_ordinary_reconcile_to_a_bounded_floor_bp_dwb_3_7() {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("fleet.sqlite"), CONFIG).unwrap();
    let mut actual = group();
    let generation = transition(&database, &actual);
    assert!(
        !database
            .reserve_fleet_capacity(GROUP, generation, true, &actual, 3)
            .unwrap()
    );
    actual.desired = 2;
    assert!(
        !database
            .reserve_fleet_capacity(GROUP, generation, true, &actual, 2)
            .unwrap()
    );
    assert!(database.gate(RECONCILE_GATE).unwrap());
    assert!(
        !database
            .reserve_fleet_capacity(GROUP, generation, true, &actual, 3)
            .unwrap()
    );
    database.release_gate(RECONCILE_GATE).unwrap();
    assert!(
        database
            .reserve_fleet_capacity(GROUP, generation, true, &actual, 3)
            .unwrap()
    );
    let reserved = database.fleet_replacement(GROUP, &actual).unwrap();
    assert_eq!(reserved.minimum_desired(3), 3);
    assert_eq!(reserved.minimum_desired(2), 2);
    assert!(!reserved.allows_idle_retirement());

    assert!(
        !database
            .reserve_fleet_capacity(GROUP, generation, false, &actual, 3)
            .unwrap()
    );
    assert!(
        database
            .fleet_replacement(GROUP, &actual)
            .unwrap()
            .allows_idle_retirement()
    );
}

#[test]
fn competing_retirements_select_one_drained_tail_with_a_verified_spare_bp_dwb_3_7() {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("fleet.sqlite"), CONFIG).unwrap();
    let mut actual = group();
    let generation = transition(&database, &actual);
    let worker_fence = NonZeroU32::new(7).unwrap();
    for member in actual.members.iter().filter(|member| member.id != SPARE) {
        prove(&database, generation, member, OLD);
        drain(&database, worker_fence, &member.id);
    }
    assert!(
        !database
            .request_fleet_retirement(GROUP, generation, &actual, FIRST, worker_fence, SPARE)
            .unwrap()
    );
    let spare = actual
        .members
        .iter()
        .find(|member| member.id == SPARE)
        .unwrap();
    prove(&database, generation, spare, NEW);
    let accepted = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            database
                .request_fleet_retirement(GROUP, generation, &actual, FIRST, worker_fence, SPARE)
                .unwrap()
        });
        let second = scope.spawn(|| {
            database
                .request_fleet_retirement(GROUP, generation, &actual, SECOND, worker_fence, SPARE)
                .unwrap()
        });
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_ne!(accepted[0], accepted[1]);
    let requested = database.fleet_replacement(GROUP, &actual).unwrap();
    assert!(!requested.allows_idle_retirement());
    let retirement = requested.retirement.unwrap();
    assert!(
        database
            .request_fleet_retirement(
                GROUP,
                generation,
                &actual,
                &retirement.instance,
                worker_fence,
                SPARE
            )
            .unwrap()
    );
    assert!(
        database
            .start_replacement_request(GROUP, &actual, &retirement, 1000)
            .unwrap()
    );
    assert!(
        !database
            .start_replacement_request(GROUP, &actual, &retirement, 1200)
            .unwrap()
    );
    assert!(
        database
            .settle_fleet_runtime(GROUP, generation, true)
            .unwrap()
            .is_none()
    );

    actual
        .members
        .retain(|member| member.id != retirement.instance);
    assert!(
        database
            .fleet_replacement(GROUP, &actual)
            .unwrap()
            .retirement
            .is_none()
    );
    assert!(
        !database
            .start_replacement_request(GROUP, &actual, &retirement, 40000)
            .unwrap()
    );
}

#[test]
fn retirement_can_recover_with_another_spare_or_cancel_before_an_aws_request_bp_dwb_3_7() {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("fleet.sqlite"), CONFIG).unwrap();
    let mut actual = group();
    let generation = transition(&database, &actual);
    let initial_fence = NonZeroU32::new(7).unwrap();
    let replacement_fence = NonZeroU32::new(8).unwrap();
    prove(&database, generation, &member(FIRST, "1"), OLD);
    prove(&database, generation, &member(SPARE, "2"), NEW);
    drain(&database, initial_fence, FIRST);
    assert!(
        database
            .request_fleet_retirement(GROUP, generation, &actual, FIRST, initial_fence, SPARE)
            .unwrap()
    );
    let restored = WorkerRuntimeObservation {
        outcome: WorkerRuntimeOutcome::Rollback,
        observed_runtime_sha256: OLD.into(),
    };
    let worker = format!("ec2-{FIRST}");
    assert!(
        database
            .finish_worker_runtime_rollout(&worker, initial_fence, &restored)
            .unwrap()
            .is_some()
    );
    assert!(
        database
            .fleet_replacement(GROUP, &actual)
            .unwrap()
            .retirement
            .is_none()
    );

    drain(&database, replacement_fence, FIRST);
    assert!(
        database
            .request_fleet_retirement(GROUP, generation, &actual, FIRST, replacement_fence, SPARE)
            .unwrap()
    );
    let intent = database
        .fleet_replacement(GROUP, &actual)
        .unwrap()
        .retirement
        .unwrap();
    assert!(
        database
            .start_replacement_request(GROUP, &actual, &intent, 1000)
            .unwrap()
    );
    assert!(
        database
            .finish_worker_runtime_rollout(&worker, replacement_fence, &restored)
            .is_err()
    );

    actual.members.retain(|member| member.id != SPARE);
    let alternate = member(OTHER_SPARE, "2");
    actual.members.push(alternate.clone());
    assert!(
        !database
            .request_fleet_retirement(
                GROUP,
                generation,
                &actual,
                FIRST,
                replacement_fence,
                OTHER_SPARE
            )
            .unwrap()
    );
    prove(&database, generation, &alternate, NEW);
    assert!(
        database
            .request_fleet_retirement(
                GROUP,
                generation,
                &actual,
                FIRST,
                replacement_fence,
                OTHER_SPARE
            )
            .unwrap()
    );
    let revised = database
        .fleet_replacement(GROUP, &actual)
        .unwrap()
        .retirement
        .unwrap();
    assert_eq!(revised.spare_instance, OTHER_SPARE);
    assert!(
        !database
            .start_replacement_request(GROUP, &actual, &revised, 1500)
            .unwrap()
    );
    assert!(
        database
            .start_replacement_request(GROUP, &actual, &revised, 32000)
            .unwrap()
    );
}

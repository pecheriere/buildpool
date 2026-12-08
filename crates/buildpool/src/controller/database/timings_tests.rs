use super::{Database, params};

#[test]
fn job_timings_report_measured_and_missing_phases() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("controller.sqlite"), super::tests::CONFIG).unwrap();

    let cases = [
        (
            "succeeded",
            Some(5_100),
            Some(5_350),
            6_000,
            [Some(100), Some(250), Some(650)],
        ),
        ("cancelled", None, None, 5_400, [Some(400), None, None]),
        (
            "failed",
            Some(5_200),
            None,
            5_500,
            [Some(200), Some(300), None],
        ),
        (
            "succeeded",
            None,
            Some(5_300),
            6_100,
            [None, None, Some(800)],
        ),
    ];
    for (status, claim, start, finish, expected) in cases {
        let id = db
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO jobs(status,config_version,submitted_ms,started_ms,finished_ms,spec,request) \
                     VALUES (?1,1,5000,?2,?3,'{}','{}')",
                    params![status, start, finish],
                )?;
                let id = tx.last_insert_rowid();
                if let Some(at) = claim {
                    tx.execute(
                        "INSERT INTO events(job_id,at_ms,kind,data) VALUES (?1,?2,'scheduling','{}')",
                        params![id, at],
                    )?;
                }
                if status == "succeeded" && claim.is_some() {
                    tx.execute(
                        "INSERT INTO events(job_id,at_ms,kind,data) VALUES (?1,5500,'scheduling','{}')",
                        [id],
                    )?;
                    tx.execute(
                        "INSERT INTO attempts(job_id,number,record) VALUES (?1,1,?2)",
                        params![id, r#"{"job":"old","attempt":1,"submitted_ms":5000,
                            "finished_ms":6000,"platform":"linux/amd64","outcome":"passed",
                            "timing":{"queue_ms":350,"connection_ms":200,"aws_start_to_ready_ms":275,
                            "source_sync_ms":90,"environment_ms":30,"execution_request_ms":400,"export_ms":20,
                            "forced_execution":false,"total_ms":1000}}"#],
                    )?;
                }
                Ok(id)
            })
            .unwrap();

        let report = db.timings(id).unwrap().unwrap();
        assert_eq!(
            [
                report.controller_queue_ms,
                report.admission_ms,
                report.after_first_start_ms
            ],
            expected,
            "job {id} ({status})"
        );
        if id == 1 {
            assert_eq!(report.elapsed_ms, Some(1_000));
            assert_eq!(report.first_start_wait_ms, Some(350));
            assert_eq!(report.attempts.len(), 1);
            let record = &report.attempts[0];
            assert_eq!(record.before_connection_ms, Some(150));
            assert_eq!(record.unattributed_ms, Some(110));
            let timing = &record.attempt.timing;
            assert_eq!(timing.connection_ms, Some(200));
            assert_eq!(timing.dagger_session_ms, None);
            assert_eq!(timing.network_checks_ms, None);
        }
    }

    let queued = db
        .transaction(|tx| {
            tx.execute(
                "INSERT INTO jobs(status,config_version,submitted_ms,spec,request) \
                 VALUES ('queued',1,5000,'{}','{}')",
                [],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .unwrap();
    let report = db.timings(queued).unwrap().unwrap();
    assert!(report.elapsed_ms.is_some_and(|elapsed| elapsed > 0));
    assert_eq!(report.controller_queue_ms, report.elapsed_ms);
    assert_eq!(report.admission_ms, None);
    assert_eq!(report.after_first_start_ms, None);
}

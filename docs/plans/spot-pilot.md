# Buildpool Spot pilot and rollout decisions

## Scope

Support a Spot pilot with the verified scheduling and draining candidate, a read-only report, and a stable Buildpool release. (owner's decision) Keep the existing Foreman controller and its On-Demand workers serving their current traffic during the pilot. **[call]** Publish the opt-in software after release verification. Use live pilot evidence to decide whether to expand Spot routing.

## Provision and preflight

Use a separate controller, SQLite database and API token, a Spot-only Auto Scaling group in us-east-2, and its own EventBridge-to-SQS notice queue. Start at zero desired instances with a maximum of two and two advertised slots per instance. Keep timed On-Demand fallback disabled for the initial scale-up and queue exercise. If the live pilot uses fallback, configure a dedicated On-Demand group capped at one instance and record its spend as part of the Spot cohort. Use a separate matched On-Demand pilot controller and cost cohort for comparison. Never point two controllers at the same pool.

**[call]** Shortlist at least three instance types with comparable CPU, RAM, architecture, and Dagger readiness across multiple AZs. Check offerings, current Spot prices, quotas and boot permissions. Use the AWS placement score to identify capacity risks during preflight. Leave runtime instance selection to Auto Scaling with `price-capacity-optimized` and enable Capacity Rebalancing. Record the effective overrides and enabled subnets. [AWS allocation strategy](https://docs.aws.amazon.com/autoscaling/ec2/userguide/allocation-strategies.html) · [AWS placement scores](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/how-sps-works.html)

## Exercise the fleet before sending real traffic

1. Start the dedicated pilot controller with fresh state. Submit six `--fresh --provider aws --spot-retries 1` commands that occupy a slot long enough to sustain the backlog through bootstrap. Observe desired capacity and ready Dagger slots separately as the fleet goes from zero to one to two, then returns to zero after the idle window.
2. Prove queue expiry and, if enabled, the On-Demand fallback threshold. Record the attempt market and worker for every test job. Submit a non-opted-in job to the On-Demand cohort and verify its placement.
3. Induce a controlled interruption only on a disposable pilot Spot instance. Verify EventBridge-to-SQS delivery, no new leases after drain, successful result retention, budgeted retries for confirmed loss, cancellation, and slot release. Verify planned retirement waits for an active job's lease. Record the actual launch, interruption and scale-in evidence. [AWS controlled Spot interruption](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/initiate-a-spot-instance-interruption.html)
4. After the safety checks pass, start two fresh measurement databases. Select comparable, restartable Foreman jobs and route a small cohort to each controller during the same representative window. Keep the synthetic jobs and injected failures outside this measurement. Match workload mix, inputs, cache warm-up and execution settings. Include the cost of idle time, warm-up, retries, EBS and any fallback in the applicable cohort's spend. Use dedicated AWS tags and retain billing evidence for the measurement window.

## Report and decision

Save EC2 instance snapshots during the measurement window so recently terminated workers retain their type and Availability Zone in the report. Collect Auto Scaling activity from the same window to show launch failures. Read both drained controller databases using the pilot reporter. The reporter measures p95 time to the first lease, failures plus interrupted jobs as a share of non-cancelled terminal jobs, share of successful jobs completed on Spot, and cost per successful job. It reports p95 completion time, cancellation, retry time, and launch trouble as context. Tag costs and snapshot inputs must cover the same cohorts.

| Pilot result | Action |
| --- | --- |
| A lease, result, routing, or cleanup safety check fails | Stop sending work to the Spot pilot. Preserve the logs and attempts, drain or cancel as appropriate, and fix the defect before a new controlled test. |
| Safety checks or costs are pending, jobs are still in flight, or either cohort has fewer than 100 successful jobs | Keep the pilot at its current size and collect the missing evidence. |
| Safety passes, but savings per successful job are below 30%, p95 first lease is more than 30 seconds slower, failure rate increases by more than one percentage point, or fewer than 80% of successful pilot jobs finish on Spot | Keep the cohort small. Use scaling activities and attempt timings to decide whether to adjust instance types and AZs, bootstrap, the idle window, or timed fallback. Rerun the paired sample. |
| Safety passes and all four measured gates pass | Expand one explicitly opted-in workload cohort. Compare the same metrics over another representative window before further expansion. |

**[call]** Treat the numerical gates as pilot defaults. Record any changes before measuring the next cohort. Spot placement score is a preflight indicator. Use observed launch and job outcomes for promotion.

### Collect the measurements

Use a scoped AWS profile and the pilot's group name. During preflight, check the approved instance types and AZs using `describe-instance-type-offerings`, `describe-spot-price-history` and `get-spot-placement-scores`. AWS placement scores use a specific request shape. Record the target capacity and instance types with the score.

Capture inventory repeatedly while pilot instances are live. Collect scaling activities for the measurement window, including launch failures that never got an instance ID. That AWS activity is useful even when there is no corresponding Buildpool attempt.

```sh
aws --profile "$pilot_profile" --region us-east-2 ec2 describe-instances \
  --filters "Name=tag:aws:autoscaling:groupName,Values=$spot_group" \
  > "spot-instances-$snapshot.json"
aws --profile "$pilot_profile" --region us-east-2 autoscaling describe-scaling-activities \
  --auto-scaling-group-name "$spot_group" > spot-scaling.json
```

Use one database per measurement cohort and start each with a fresh queue. Drain both controllers before reporting. Run from the tagged source checkout. The inputs are read-only, and the report is JSON. Repeat `--spot-inventory` and `--spot-scaling-activities` for additional snapshots. Supply the total observed spend for each cohort. Omit costs or leave safety pending while collecting evidence.

```sh
python3 scripts/spot_pilot_report.py \
  --spot-db spot.sqlite --baseline-db on-demand.sqlite \
  --spot-cost-usd "$spot_cost" --baseline-cost-usd "$on_demand_cost" \
  --spot-inventory "spot-instances-$snapshot.json" \
  --spot-scaling-activities spot-scaling.json --safety passed
```

Use `--safety passed` after recording the controlled checks above. The reporter also stops on an observed Spot lease without opt-in or an attempt following a recorded command result. Failed or interrupted jobs count in the failure-rate gate even when they never obtained a lease. Cancelled jobs are reported separately. Early launch or inventory data that AWS could not supply stays unknown.

## Implement and release

- Keep Spot scheduling and draining behind the existing job opt-in and fleet configuration. Use the existing attempt history for measurement and a read-only reporter for the AWS joins and decision logic.
- Verify the reporter with synthetic SQLite and AWS fixtures. Verify formatting, locked tests and builds on the dedicated Linux test worker, and use the real Dagger engine for acceptance. The real cloud pilot uses the released binary.
- Prepare Buildpool 0.3.2 on the verified upstream baseline. Run CI, merge the release PR, and publish by signing the matching tag from the merged commit. Verify GitHub release assets, crates.io, and the Homebrew tap. Publishing the binary and moving live Foreman traffic are separate operational steps.

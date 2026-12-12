# Buildpool control console

The console shows recent jobs, queues, leases, worker health, utilization, and estimated AWS compute across Buildpool controllers. It serves a responsive single-page UI from the Mac over loopback. Tailscale Serve can publish that loopback address to your tailnet. Buildpool scheduling and credentials stay on their existing hosts.

## Connect controllers

Use Buildpool controllers that support `/v1/observer`. Start each controller with a distinct `BUILDPOOL_OBSERVER_TOKEN` of at least 24 printable, non-whitespace characters in its service environment. Select it for a `controller` entry through an environment variable on the Mac. Keep observer tokens in the service secret store or inject them with your existing 1Password setup. Use different tokens for job submission and maintenance.

Use a loopback URL for the controller on the Mac. For a controller on another host, use an HTTPS origin reachable from the Mac across the tailnet, or use an authenticated tunnel that terminates at a loopback port. Restrict controller access to the Mac where possible. A controller URL names the origin, without a path. The console queries two fixed routes and rejects redirects. It handles controller downtime independently and marks the last available data stale.

Copy `control.example.toml` to a local configuration file and fill in the connection labels and origins. Python 3.11 or later is required. The gateway uses the standard library.

```sh
python3 control-ui/serve.py --config /path/to/control.toml
```

The browser connects to `http://127.0.0.1:7380` by default. Run the gateway under your Mac service manager when it should survive user logouts or restarts. Keep its working configuration and secret injection with that service.

## Access from a phone

Add the Mac's exact MagicDNS hostname, without the port, to `tailscale_hosts`. Use a Serve port that is free on the Mac. For example, this exposes the console over tailnet HTTPS on port 8443.

```sh
tailscale serve --bg --https=8443 http://127.0.0.1:7380
```

Use the Serve URL on the phone. The console relies on tailnet policy for access and has no separate login. Restrict access to the devices and people allowed to see the Buildpool data. The console expects to serve from the origin root. [Tailscale Serve reference](https://tailscale.com/docs/reference/tailscale-cli/serve)

## Interpret the data

- Worker state and active leases are separate. The lease-free count covers observed up workers with no leases that are not draining, retiring, or paused. A lease-free host may still be waiting for engine admission checks.
- The dashboard uses the browser's local calendar day. The success denominator includes completed successes, failures, and interruptions. Cancellations are reported separately. Job results reflect Buildpool's work. For example, a CI job can successfully build a test archive before GitHub runs the tests.
- The compute run rate uses the active AWS workers and the latest known rates. Spend today accrues over observed running time. The end-of-day projection assumes today's current rate holds. Spot estimates use the instance type and Availability Zone. On-Demand estimates use published AWS Price List rates. Compute excludes EBS, data transfer, discounts, taxes, and Mac operating costs. Missing prices and observation gaps leave the total partial.
- Resource samples carry their age and coverage. p95 describes the observed samples for that worker. Aggregating worker p95s does not produce a valid fleet p95.

### AWS data sources

The controller uses its existing region and AWS credentials to find EC2 instances and Auto Scaling group members. Install AWS CLI v2 on an observing AWS controller for CloudWatch and On-Demand price lookups. Its role needs read access for `ec2:DescribeInstances`, `autoscaling:DescribeAutoScalingGroups`, `ec2:DescribeSpotPriceHistory`, `pricing:GetProducts`, and `cloudwatch:GetMetricData`. Published On-Demand rates come from the AWS Price List endpoint independently of the fleet's region. [AWS Price List API](https://docs.aws.amazon.com/aws-cost-management/latest/APIReference/API_pricing_GetProducts.html) · [EC2 Spot price history](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DescribeSpotPriceHistory.html)

EC2 basic monitoring is typically five-minute CPU data. Detailed monitoring, where enabled, publishes at one-minute resolution. For EC2 memory, publish `CWAgent` `mem_used_percent` with only `InstanceId` as its dimension. Install the CloudWatch agent as part of your worker bootstrap and give its role permission to publish the metric. AWS memory stays unavailable when the worker does not publish it. [EC2 monitoring](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/using-cloudwatch.html) · [CloudWatch agent configuration](https://docs.aws.amazon.com/AmazonCloudWatch/latest/monitoring/CloudWatch-Agent-Configuration-File-Details.html)

On the Mac, the observing controller can sample an already-running local Colima guest when its configured Docker endpoint identifies the guest. Ensure `docker` and `colima` are available in its service environment. Observing a stopped guest does not start it.

## Test the gateway

The gateway tests use loopback HTTP, including failed controller reads, redirect handling, and unsupported request methods. Run them from this directory with `python3 -m unittest -v`.

## Lido views

Overview links current worker leases and waiting jobs to Workers and Jobs.
The Workers page shows slot occupancy, worker state, prices and host resource
samples. A lease is separate from engine readiness. The console has no write
actions.

Jobs retains the full day outcome chart. The banner and phase summary use the
latest 25 jobs per included controller in the selected day, including open
jobs. Filter by a fixed operation category to compare similar runs. The
observer does not send command arguments, environment, source paths or logs.
The duration summary uses finished jobs. First wait is submission to first
start when available. An open job's elapsed time ends at the last observation.

Expand a row to inspect the most recent 16 recorded attempts. The execution
column sums observed execution requests across those attempts. Each phase
average uses only attempts of finished jobs with that measurement. The bar
shows the share of measured attempt time. The slider walks accumulated
durations, not traced timestamps. Connection time is split out of queue time
when known. EC2 startup and connection substeps can overlap admission. Other
is the remainder of the attempt. A missing measurement is never treated as
zero. Older controllers still show submission, start and finish times.

Worker CPU and RAM are the highest displayed worker samples between job start
and finish (or observation for an open job). They include other workloads
and can miss short peaks. Jobs with known retries omit these samples. True
per-job resource usage requires separate instrumentation.

Git blob hit rate divides total hits by total lookups. Avoided downloads
count the raw payload size of distinct blobs already cached per Git object
transfer. Byte totals include only attempts reporting those counters.
The source mirror flag describes how source was imported. Forced execution
means command replay was disabled. Neither indicates an engine cache hit.

### Older Studio controllers

On a trusted, co-located console, a loopback controller entry may set
`local_history` to the absolute path of its SQLite database. This optional
compatibility setting requires local read access. The default is API-only.
After a successful observer response without attempt fields, the gateway
opens SQLite read-only, verifies the observer ID, and looks up only numeric
timings and flags plus fixed operation categories for the returned job IDs and
submission timestamps. Once the observer supplies attempts,
the gateway skips SQLite and the setting can be removed.

### Worker resources

The Workers list and details distinguish shared VM capacity, one VM per
slot, and explicit CPU and memory limits per Dagger engine. Shared slots
compete for resources. Dividing host capacity by the slot count does not
give an enforced limit. When available, the console shows published
[C7i instance defaults](https://aws.amazon.com/ec2/instance-types/c7i/)
separately from configured limits. Defaults may differ from a particular
machine's CPU options. Missing measurements remain unavailable.

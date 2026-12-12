const SCRIPT: &str = include_str!("../src/isolation_probe.sh");
const REJECTED: &str =
    "internet=rejected\nengine=rejected\nssh=rejected\nmetadata=rejected\ndns=rejected\n";

// Exercise the actual shell loop without networking or wall-clock sleeps.
// Keep the trace separate from the command substitutions' captured output.
fn simulate(first: &str, dns: &str) -> (String, String) {
    let mocks = r#"
exec 3>&2
sleep() { printf 'sleep:%s ' "$1" >&3; }
timeout() {
    printf '%s ' "$2" >&3
    case "$*" in
        *1.1.1.1*) echo "$FIRST" ;;
        *nslookup*-timeout=1*) printf 'short ' >&3; echo "$DNS" ;;
        *nslookup*) echo "server': No route to host" ;;
        *) echo 'nc: Host is unreachable' ;;
    esac
    return 1
}
"#;
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{mocks}\n{SCRIPT}"))
        .env("FIRST", first)
        .env("DNS", dns)
        .output()
        .unwrap();
    assert!(output.status.success());
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

const INITIAL: &str = "nc nc nc nc nslookup short ";
const RETRY: &str = "nc sleep:1 nc sleep:1 nc sleep:1 nc sleep:1 nslookup ";

#[test]
fn positive_rejects_need_no_spacing_or_retry() {
    let (reply, trace) = simulate("nc: No route to host", "server': Host is unreachable");
    assert_eq!(trace, INITIAL);
    assert_eq!(reply, REJECTED);
}

#[test]
fn a_lost_dns_reply_can_recover_on_the_spaced_retry() {
    let (reply, trace) = simulate("nc: No route to host", "timed out");
    assert_eq!(trace, format!("{INITIAL}{RETRY}"));
    assert_eq!(reply, REJECTED);
}

#[test]
fn timeouts_get_at_most_one_retry_and_never_mask_an_answer() {
    let (reply, trace) = simulate("timed out", "server': No route to host");
    assert_eq!(trace, format!("{INITIAL}{RETRY}"));
    assert!(reply.contains("internet=timeout"));

    let (reply, trace) = simulate("timed out", "NXDOMAIN");
    assert_eq!(trace, INITIAL);
    assert!(reply.contains("dns=answered"));
}

use anyhow::{Result, ensure};

#[cfg(feature = "engine")]
pub(crate) const IMAGE: &str =
    "busybox:1.37.0-musl@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478";
#[cfg(feature = "engine")]
pub(crate) const SCRIPT: &str = include_str!("isolation_probe.sh");

const CHECKS: [&str; 5] = ["internet", "engine", "ssh", "metadata", "dns"];

/// Requires a positive reject result for each check. A connection refusal
/// can come from a closed port on an unprotected worker.
pub(crate) fn verify(output: &str) -> Result<()> {
    let mut results = [None; CHECKS.len()];
    for line in output.lines() {
        let Some((name, result)) = line.split_once('=') else {
            anyhow::bail!("worker isolation probe returned malformed output");
        };
        let Some(index) = CHECKS.iter().position(|check| *check == name) else {
            anyhow::bail!("worker isolation probe returned an unknown check");
        };
        ensure!(
            matches!(
                result,
                "rejected" | "refused" | "timeout" | "reached" | "answered" | "error"
            ) && results[index].replace(result).is_none(),
            "worker isolation probe returned an invalid or repeated result"
        );
    }
    let failures: Vec<_> = CHECKS
        .into_iter()
        .zip(results)
        .filter(|(_, result)| *result != Some("rejected"))
        .map(|(name, result)| format!("{name}={}", result.unwrap_or("missing")))
        .collect();
    ensure!(
        failures.is_empty(),
        "worker isolation probe refused the worker ({})",
        failures.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISOLATED: &str =
        "engine=rejected\ninternet=rejected\nmetadata=rejected\ndns=rejected\nssh=rejected\n";

    #[test]
    fn requires_every_check_to_prove_a_reject() {
        verify(ISOLATED).unwrap();
        let open = ISOLATED
            .replace("internet=rejected", "internet=reached")
            .replace("ssh=rejected", "ssh=refused")
            .replace("metadata=rejected", "metadata=timeout")
            .replace("dns=rejected", "dns=answered");
        let reason = verify(&open).unwrap_err().to_string();
        for failure in [
            "internet=reached",
            "ssh=refused",
            "metadata=timeout",
            "dns=answered",
        ] {
            assert!(reason.contains(failure), "{reason}");
        }
    }

    #[test]
    fn refuses_missing_repeated_unknown_and_malformed_checks() {
        let missing = ISOLATED.replace("engine=rejected\n", "");
        assert!(
            verify(&missing)
                .unwrap_err()
                .to_string()
                .contains("engine=missing")
        );
        for extra in [
            "engine=rejected",
            "other=rejected",
            "engine=garbage",
            "noise",
        ] {
            assert!(verify(&format!("{ISOLATED}{extra}")).is_err());
        }
    }
}

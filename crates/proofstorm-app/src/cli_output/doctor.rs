//! `storm doctor`: one line per check, each cause said once, then what to do.
use super::{Finish, errors, screen::Paint};
use serde_json::Value;
use std::fmt::Write as _;

/// What the checks found, for the verdict line.
#[derive(Default)]
struct Tally {
    failed: usize,
    stopped: bool,
    /// Failed checks' headlines and names, so a repeated cause is said once.
    seen: Vec<(String, String)>,
    /// What to do, each piece once.
    advice: Vec<String>,
}

pub(super) fn summary(value: &Value, finish: &Finish) -> String {
    let paint = finish.paint;
    let checks = value["checks"].as_array().cloned().unwrap_or_default();
    let width = checks
        .iter()
        .map(|check| label(check).chars().count())
        .max()
        .unwrap_or(0)
        + 2;
    let mut out = String::new();
    let mut tally = Tally::default();
    for check in &checks {
        out.push_str(&line(check, width, paint, &mut tally));
    }
    let verdict = if tally.failed > 0 {
        let text = format!("{} of {} checks failed", tally.failed, checks.len());
        format!("{} {}", paint.red("✗"), paint.bold(&text))
    } else if tally.stopped {
        format!(
            "{} {}",
            paint.yellow("!"),
            paint.bold("Proofstorm is stopped")
        )
    } else {
        format!(
            "{} {}",
            paint.green("✓"),
            paint.bold("Proofstorm is healthy")
        )
    };
    let _ = writeln!(out, "\n  {verdict}");
    // Recreating runs setup, and plain setup would refuse: say only the one.
    if checks
        .iter()
        .any(|check| check["code"] == proofstorm_app::bootstrap::EARLIER_RELEASE)
    {
        tally.advice.retain(|next| !next.ends_with(" setup."));
    }
    for next in &tally.advice {
        let _ = writeln!(
            out,
            "    {}",
            errors::show_commands(&errors::mark_commands(next), paint)
        );
    }
    out
}

fn label(check: &Value) -> String {
    match check["name"].as_str().unwrap_or("check") {
        "docker" => "Docker".into(),
        "controller_compatibility" => "Controller".into(),
        "tools" => "Tools".into(),
        "store" => "Cell data".into(),
        "runtime" => "Runtime".into(),
        other => other.replace('_', " "),
    }
}

/// One check: ✓ with what was found, ! for a stopped runtime, or ✗ with why.
fn line(check: &Value, width: usize, paint: Paint, tally: &mut Tally) -> String {
    let name = label(check);
    let details = &check["details"];
    if check["ok"] == true && details["state"] == "stopped" {
        tally.stopped = true;
        tally.advice.push(format!(
            "Run {} start to resume it.",
            proofstorm_app::command_name()
        ));
        return format!("  {} {name:width$}stopped\n", paint.yellow("!"));
    }
    if check["ok"] == true {
        let found = match check["name"].as_str() {
            Some("docker") => format!(
                "{} CPUs · {} GiB memory",
                details["docker_cpus"].as_u64().unwrap_or(0),
                // Rounded, as setup's Docker step shows it.
                (details["docker_memory_bytes"].as_u64().unwrap_or(0) + (1 << 29)) >> 30
            ),
            Some("tools") => "checksums verified".into(),
            Some("store") if details["exists"] == false => "none saved yet".into(),
            Some("store") => "readable by this release".into(),
            Some("runtime") => "controller ready".into(),
            Some("controller_compatibility") => "matches this build".into(),
            _ => "ok".into(),
        };
        return format!(
            "  {} {name:width$}{}\n",
            paint.green("✓"),
            paint.dim(&found)
        );
    }
    tally.failed += 1;
    let chain: Vec<String> = check["chain"].as_array().map_or_else(
        || vec![check["message"].as_str().unwrap_or("failed").to_owned()],
        |chain| {
            chain
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        },
    );
    let message = errors::Message::from_chain(chain.into_iter());
    if let Some(next) = message
        .advice
        .clone()
        .filter(|next| !tally.advice.contains(next))
    {
        tally.advice.push(next);
    }
    if let Some((_, first)) = tally
        .seen
        .iter()
        .find(|(headline, _)| *headline == message.headline)
    {
        let same = format!("same cause as {first}");
        return format!("  {} {name:width$}{}\n", paint.red("✗"), paint.dim(&same));
    }
    let mut out = format!("  {} {name:width$}{}\n", paint.red("✗"), message.headline);
    for cause in &message.causes {
        let _ = writeln!(out, "    {}{}", " ".repeat(width), paint.dim(cause));
    }
    tally.seen.push((message.headline, name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(value: &Value) -> String {
        summary(value, &Finish::default())
    }

    #[test]
    fn each_cause_is_said_once_and_the_fix_comes_last() {
        let advice =
            "checkout controller has not been deployed for this build; run proofstorm setup";
        let report = json!({"ok": false, "checks": [
            {"name": "docker", "ok": true, "details": {"docker_cpus": 16, "docker_memory_bytes": 33_597_669_376_u64}},
            {"name": "controller_compatibility", "ok": false, "message": advice, "chain": [advice]},
            {"name": "tools", "ok": true, "details": {"checksums_verified": true}},
            {"name": "runtime", "ok": false, "message": advice, "chain": [advice]},
        ]});
        assert_eq!(
            render(&report),
            [
                "  ✓ Docker      16 CPUs · 31 GiB memory",
                "  ✗ Controller  Checkout controller has not been deployed for this build",
                "  ✓ Tools       checksums verified",
                "  ✗ Runtime     same cause as Controller",
                "",
                "  ✗ 2 of 4 checks failed",
                "    Run proofstorm setup.",
                "",
            ]
            .join("\n")
        );
    }

    #[test]
    fn unreadable_cell_data_says_to_recreate() {
        let earlier = "the saved cells are from an earlier release, and this release can't read them; run storm setup --recreate, which deletes all cells";
        let report = json!({"ok": false, "checks": [
            {"name": "tools", "ok": true, "details": {"checksums_verified": true}},
            {"name": "store", "ok": false, "message": earlier, "chain": [earlier], "code": "earlier_release"},
            {"name": "runtime", "ok": true, "details": {"controller_ready": true}},
        ]});
        assert_eq!(
            render(&report),
            [
                "  ✓ Tools      checksums verified",
                "  ✗ Cell data  The saved cells are from an earlier release, and this release can't read them",
                "  ✓ Runtime    controller ready",
                "",
                "  ✗ 1 of 3 checks failed",
                "    Run storm setup --recreate, which deletes all cells.",
                "",
            ]
            .join("\n")
        );
        // Tools needing setup too: recreating covers it, so plain setup isn't offered.
        let tools = "k3d is missing or changed; run storm setup";
        let both = render(&json!({"ok": false, "checks": [
            {"name": "tools", "ok": false, "message": tools, "chain": [tools]},
            {"name": "store", "ok": false, "message": earlier, "chain": [earlier], "code": "earlier_release"},
        ]}));
        assert!(both.contains("Run storm setup --recreate"), "{both}");
        assert!(!both.contains("Run storm setup.\n"), "{both}");
        let fresh = render(&json!({"ok": true, "checks": [
            {"name": "store", "ok": true, "details": {"exists": false}}]}));
        assert!(fresh.contains("✓ Cell data  none saved yet"), "{fresh}");
        let saved = render(&json!({"ok": true, "checks": [
            {"name": "store", "ok": true, "details": {"exists": true}}]}));
        assert!(
            saved.contains("✓ Cell data  readable by this release"),
            "{saved}"
        );
    }

    #[test]
    fn a_stopped_runtime_is_not_healthy_and_says_how_to_resume() {
        let report = json!({"ok": true, "checks": [
            {"name": "runtime", "ok": true, "details": {"state": "stopped"}},
        ]});
        let text = render(&report);
        assert!(text.starts_with("  ! Runtime  stopped\n"), "{text}");
        assert!(text.contains("! Proofstorm is stopped") && text.contains("start to resume it"));
        let healthy = render(&json!({"ok": true, "checks": [
            {"name": "tools", "ok": true, "details": {}}]}));
        assert!(healthy.contains("✓ Proofstorm is healthy"));
        // Older reports carry only the joined message.
        let old = render(&json!({"ok": false, "checks": [
            {"name": "tools", "ok": false, "message": "k3d is missing or changed; run storm setup"}]}));
        assert!(
            old.starts_with("  ✗ Tools  k3d is missing or changed\n"),
            "{old}"
        );
    }
}

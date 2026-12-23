use serde_json::Value;
use std::{fs, process::Command};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_inferwhy"));
    command.args(["resilience", "--json"]);
    command
}

#[test]
fn classifies_every_fault_over_http_and_recovers() -> Result {
    let out = cli().args(["--interval-ms", "0"]).output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["schema"], "inferwhy.resilience.v1");
    assert_eq!(report["passed"], true);
    let cases = report["scenarios"].as_array().ok_or("missing scenarios")?;
    assert_eq!(cases.len(), 4);
    for (s, (fault, category)) in cases.iter().zip([
        ("timeout", "timeout"),
        ("rate-limit", "rate_limit"),
        ("interrupted", "incomplete"),
        ("server-error", "server"),
    ]) {
        assert_eq!(s["fault"], fault);
        assert_eq!(s["expected_failure"], category);
        assert_eq!(s["baseline"]["received"], true);
        assert_eq!(s["detected"], 2);
        assert_eq!(s["passed"], true);
        for p in s["injected"].as_array().ok_or("missing injected probes")? {
            assert_eq!(p["received"], true);
            assert_eq!(p["failure"], category);
        }
        let probes = s["recovery"].as_array().ok_or("missing recovery")?;
        assert_eq!(probes.len(), 3);
        assert!(
            probes
                .iter()
                .all(|p| p["received"] == true && p["failure"].is_null())
        );
        assert!(
            s["first_success_ms"].as_f64().ok_or("first success")?
                <= s["confirmed_ms"].as_f64().ok_or("confirmed")?
        );
    }
    Ok(())
}

#[test]
fn strict_deadline_preserves_report_without_overwriting() -> Result {
    let path = std::env::temp_dir().join(format!(
        "PRIVATE_MARKER-{}-resilience.json",
        std::process::id()
    ));
    let run = || {
        cli()
            .args([
                "--fault",
                "interrupted,rate-limit",
                "--failures",
                "1",
                "--interval-ms",
                "20",
                "--recovery-probes",
                "1",
                "--max-recovery-ms",
                "1",
                "--save",
            ])
            .arg(&path)
            .output()
    };
    let out = run()?;
    assert_eq!(out.status.code(), Some(4));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE_MARKER"));
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["passed"], false);
    for i in 0..2 {
        let s = &report["scenarios"][i];
        assert_eq!(s["reason"], "recovery_too_slow");
        assert_eq!(s["first_success_ms"], s["confirmed_ms"]);
        assert_eq!(s["detected"], 1);
    }
    assert_eq!(run()?.status.code(), Some(1));
    assert_eq!(out.stdout, fs::read(&path)?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
    }
    fs::remove_file(path)?;
    Ok(())
}

#[test]
fn later_success_does_not_erase_a_failed_recovery_probe() -> Result {
    let out = cli()
        .args([
            "--fault",
            "server-error",
            "--timeout-ms",
            "200",
            "--restore-delay-ms",
            "500",
            "--interval-ms",
            "0",
        ])
        .output()?;
    assert_eq!(out.status.code(), Some(4));
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let s = &report["scenarios"][0];
    assert_eq!(s["reason"], "recovery_failed");
    assert_eq!(s["recovery"][0]["failure"], "timeout");
    assert!(s["first_success_ms"].is_number());
    assert!(s["confirmed_ms"].is_null());
    Ok(())
}

#[test]
fn bounds_work_and_rejects_external_targets() -> Result {
    for args in [
        ["--port", "8080"],
        ["--fault", "unknown"],
        ["--timeout-ms", "0"],
        ["--failures", "0"],
        ["--recovery-probes", "0"],
        ["--interval-ms", "2001"],
        ["--restore-delay-ms", "5001"],
    ] {
        assert_eq!(cli().args(args).output()?.status.code(), Some(2));
    }
    assert_eq!(
        cli()
            .args(["--fault", "timeout,timeout,timeout,timeout,timeout"])
            .output()?
            .status
            .code(),
        Some(1)
    );
    Ok(())
}

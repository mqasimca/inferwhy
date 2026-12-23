use axum::{Router, routing::post};
use inferwhy::{Report, Workload, distribution, stream::Sample, telemetry::Telemetry};
use serde_json::{Value, json};
use std::{
    fs,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_inferwhy"))
}

#[test]
fn tails_and_buckets_use_inclusive_limits() -> Result {
    let d = distribution((1..=100).map(f64::from).collect()).ok_or("empty")?;
    assert_eq!(d.p90, Some(90.));
    assert_eq!(d.p99, Some(99.));
    assert_eq!(d.histogram, Some([5, 5, 15, 25, 50, 0, 0, 0, 0, 0, 0]));
    let d = distribution(vec![0., 5000., 5000.001]).ok_or("empty")?;
    assert_eq!(d.histogram, Some([1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1]));
    Ok(())
}

#[test]
fn rejects_invalid_schedules_and_objectives() -> Result {
    for args in [
        ["--rps", "0"],
        ["--duration", "3601"],
        ["--min-success-pct", "NaN"],
        ["--min-success-pct", "101"],
        ["--min-success-pct", "0"],
        ["--max-throughput-drop", "1"],
    ] {
        assert_eq!(
            cli().arg("load").args(args).output()?.status.code(),
            Some(2)
        );
    }
    let out = cli()
        .args(["load", "--rps", "200", "--duration", "3600"])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("100000"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_arrivals_drop_under_pressure_and_drain() -> Result {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            count.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_millis(1100)).await;
                concat!(include_str!("fixtures/completion.sse"), "\n")
            }
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port().to_string();
    let handle = tokio::spawn(async move { axum::serve(socket, server).await });
    let dir = std::env::temp_dir().join(format!("inferwhy-load-{}-{port}", std::process::id()));
    fs::create_dir(&dir)?;
    let saved = dir.join("summary.json");
    let md = dir.join("report.md");
    let run = || {
        cli()
            .args([
                "load",
                "--duration",
                "1",
                "--rps",
                "4",
                "-c",
                "1",
                "--port",
                &port,
                "--warmup",
                "0",
                "--model",
                "PRIVATE_MARKER",
                "--no-gpu",
                "--no-metrics",
                "--json",
                "--save",
            ])
            .arg(&saved)
            .arg("--markdown")
            .arg(&md)
            .output()
    };
    let out = run()?;
    assert_eq!(out.status.code(), Some(4));
    let r: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(r["succeeded"], 1);
    assert_eq!(r["failures"]["at_capacity"], 3);
    assert_eq!(r["objectives"][0]["observed"], 25.);
    assert!(r["wall_ms"].as_f64().is_some_and(|n| n >= 1100.));
    assert_eq!(r, serde_json::from_slice::<Value>(&fs::read(&saved)?)?);
    let markdown = fs::read_to_string(&md)?;
    assert!(markdown.contains("FAIL") && markdown.contains("Latency distribution"));
    for file in [&saved, &md] {
        assert!(!fs::read_to_string(file)?.contains("PRIVATE_MARKER"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
        }
    }
    assert_eq!(run()?.status.code(), Some(1));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        cli()
            .arg("slo")
            .arg(&saved)
            .args(["--min-success-pct", "25"])
            .output()?
            .status
            .success()
    );
    assert_eq!(
        cli()
            .arg("slo")
            .arg(&saved)
            .args(["--min-success-pct", "25", "--max-p99-ms", "5000"])
            .output()?
            .status
            .code(),
        Some(4)
    );
    handle.abort();
    fs::remove_dir_all(dir)?;
    Ok(())
}

fn measurements(ms: f64) -> Report {
    Report::new(
        Workload {
            requests: 100,
            concurrency: 4,
            max_tokens: 8,
            warmup: 0,
            prompt_repeats: 1,
        },
        (0..100)
            .map(|_| {
                Ok(Sample {
                    first_ms: ms,
                    elapsed_ms: ms * 2.,
                    completion_tokens: Some(8),
                    decode_ms_per_token: None,
                })
            })
            .collect(),
        8000.,
        Telemetry::default(),
    )
}

#[test]
fn offline_verdict_and_markdown_distinguish_slo_and_regression() -> Result {
    let dir = std::env::temp_dir().join(format!("inferwhy-policy-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let base = dir.join("base.json");
    let candidate = dir.join("candidate.json");
    let note = dir.join("delta.md");
    fs::write(&base, serde_json::to_vec(&measurements(100.))?)?;
    fs::write(&candidate, serde_json::to_vec(&measurements(125.))?)?;
    let assess = || {
        let mut command = cli();
        command.arg("slo").arg(&candidate).args([
            "--json",
            "--max-first-ms",
            "125",
            "--max-end-ms",
            "250",
            "--max-p99-ms",
            "250",
            "--min-tokens-per-second",
            "100",
        ]);
        command
    };
    assert!(assess().output()?.status.success());
    let out = assess()
        .arg("--baseline")
        .arg(&base)
        .arg("--markdown")
        .arg(&note)
        .output()?;
    assert_eq!(out.status.code(), Some(3));
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(data["passed"], false);
    assert_eq!(
        data["regression"]["regressions"],
        json!(["first-output p95", "end-to-end p95"])
    );
    assert!(fs::read_to_string(&note)?.contains("Regression check · FAIL"));
    assert!(
        assess()
            .arg("--baseline")
            .arg(&base)
            .args(["--max-latency-increase", "25"])
            .output()?
            .status
            .success()
    );
    let mut old = serde_json::to_value(measurements(100.))?;
    old["end_to_end_ms"]["p99"] = Value::Null;
    fs::write(&candidate, serde_json::to_vec(&old)?)?;
    let out = assess().output()?;
    assert_eq!(out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&out.stdout).contains("unavailable"));
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn rejects_unmatched_or_corrupt_paced_reports() -> Result {
    let dir = std::env::temp_dir().join(format!("inferwhy-mismatch-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let base = dir.join("base.json");
    let candidate = dir.join("candidate.json");
    let mut data = serde_json::to_value(measurements(50.))?;
    fs::write(&base, serde_json::to_vec(&data)?)?;
    data["schema"] = json!(2);
    data["schedule"] = json!({"duration_seconds":5,"requests_per_second":20,"timeout_seconds":60});
    fs::write(&candidate, serde_json::to_vec(&data)?)?;
    let check = || {
        cli()
            .arg("slo")
            .arg(&candidate)
            .arg("--baseline")
            .arg(&base)
            .arg("--json")
            .output()
    };
    let out = check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(serde_json::from_slice::<Value>(&out.stdout)?["comparison_error"].is_string());
    fs::write(&base, serde_json::to_vec(&data)?)?;
    assert!(check()?.status.success());
    data["schedule"]["duration_seconds"] = json!(4);
    data["schedule"]["requests_per_second"] = json!(25);
    fs::write(&candidate, serde_json::to_vec(&data)?)?;
    assert_eq!(check()?.status.code(), Some(1));
    for (path, value) in [
        ("/schema", 1),
        ("/schedule/duration_seconds", 2),
        ("/first_output_ms/p99", 1),
        ("/end_to_end_ms/histogram/0", 555),
    ] {
        let mut broken = data.clone();
        *broken.pointer_mut(path).ok_or("bad fixture pointer")? = json!(value);
        fs::write(&candidate, serde_json::to_vec(&broken)?)?;
        assert_eq!(
            cli().arg("report").arg(&candidate).output()?.status.code(),
            Some(1)
        );
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn capacity_validates_the_entire_grid_before_discovery() -> Result {
    for (args, message) in [
        (vec![], "specify"),
        (vec!["--max-end-ms", "1", "--levels", "2,2"], "distinct"),
        (vec!["--max-first-ms", "2", "--rates", "3,1,3"], "distinct"),
        (
            vec!["--max-first-ms", "2", "--duration", "19"],
            "20 scheduled",
        ),
        (
            vec!["--max-p99-ms", "2", "--duration", "99"],
            "100 scheduled",
        ),
        (vec!["--max-p99-ms", "2", "--duration", "3600"], "100000"),
    ] {
        let out = cli().arg("capacity").args(args).output()?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains(message));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_rejects_late_failures_and_stops_at_smallest_passing_cap() -> Result {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let i = count.fetch_add(1, Ordering::SeqCst);
            async move {
                // One failure in the second round, then fail all requests after four rounds.
                if i == 25 || i >= 100 {
                    "invalid"
                } else {
                    concat!(include_str!("fixtures/completion.sse"), "\n")
                }
            }
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port().to_string();
    let handle = tokio::spawn(async move { axum::serve(socket, server).await });
    let dir = std::env::temp_dir().join(format!("inferwhy-capacity-{}-{port}", std::process::id()));
    let command = || {
        let mut cmd = cli();
        cmd.args([
            "capacity",
            "--duration",
            "1",
            "--port",
            &port,
            "--warmup",
            "0",
            "--model",
            "PRIVATE_MARKER",
            "--no-gpu",
            "--no-metrics",
            "--max-first-ms",
            "5000",
            "--json",
        ]);
        cmd
    };
    let run = || {
        command()
            .args(["--rates", "20,25", "--levels", "8,4,6", "--save-dir"])
            .arg(&dir)
            .output()
    };
    let out = run()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE_MARKER"));
    let r: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        r,
        serde_json::from_slice::<Value>(&fs::read(dir.join("capacity.json"))?)?
    );
    assert_eq!(r["recommendation"], json!({"rps":25,"concurrency":6}));
    assert_eq!(r["at_rate_ceiling"], true);
    assert_eq!(r["trials"].as_array().map(Vec::len), Some(4));
    assert_eq!(r["trials"][1]["passed"], false);
    assert_eq!(r["trials"][1]["succeeded"], 24);
    assert_eq!(run()?.status.code(), Some(1));
    assert_eq!(calls.load(Ordering::SeqCst), 100);
    assert!(
        cli()
            .arg("slo")
            .arg(dir.join("rps-25-c6-round-2.json"))
            .args(["--max-first-ms", "5000"])
            .output()?
            .status
            .success()
    );
    check_capacity_report(&dir, &r)?;
    let failed = command()
        .args(["--rates", "20,25", "--levels", "4", "--save-dir"])
        .arg(dir.join("failed"))
        .output()?;
    assert_eq!(failed.status.code(), Some(4));
    let r: Value = serde_json::from_slice(&failed.stdout)?;
    assert_eq!(r["recommendation"], Value::Null);
    assert_eq!(r["trials"].as_array().map(Vec::len), Some(2));
    assert_eq!(r["trials"][1]["rps"], 20);
    let failed_report = cli()
        .arg("capacity-report")
        .arg(dir.join("failed"))
        .arg("--json")
        .output()?;
    assert_eq!(failed_report.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<Value>(&failed_report.stdout)?["recommendation"],
        Value::Null
    );
    fs::remove_dir_all(dir)?;
    handle.abort();
    Ok(())
}

#[test]
fn saved_latency_preserves_the_measured_value() -> Result {
    let observed = 398.31989400000003_f64;
    let stored = serde_json::to_vec(&observed)?;
    assert_eq!(serde_json::from_slice::<f64>(&stored)?, observed);
    Ok(())
}

fn check_capacity_report(dir: &std::path::Path, search: &Value) -> Result {
    let report = || {
        let mut cmd = cli();
        cmd.arg("capacity-report").arg(dir);
        cmd
    };
    let md = dir.join("report.md");
    let generate = || report().args(["--json", "--markdown"]).arg(&md).output();
    let out = generate()?;
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(value["schema"], "inferwhy.capacity-report.v1");
    assert_eq!(value["trials"], search["trials"]);
    assert_eq!(value["recommendation"], search["recommendation"]);
    assert_eq!(value["rerun_argv"][1], "capacity");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE_MARKER"));
    let body = fs::read_to_string(&md)?;
    assert!(body.contains("25 requests/s") && body.contains("24/25") && body.contains("n/a"));
    assert_eq!(report().output()?.stdout, body.as_bytes());
    assert_eq!(generate()?.status.code(), Some(1));
    let summary = dir.join("capacity.json");
    let mut forged = search.clone();
    forged["recommendation"]["rps"] = json!(20);
    fs::write(&summary, serde_json::to_vec(&forged)?)?;
    let invalid = dir.join("invalid.md");
    assert_eq!(
        report()
            .arg("--markdown")
            .arg(&invalid)
            .output()?
            .status
            .code(),
        Some(1)
    );
    assert!(!invalid.exists());
    fs::write(summary, serde_json::to_vec(search)?)?;
    let path = dir.join("rps-25-c6-round-2.json");
    let mut round: Value = serde_json::from_slice(&fs::read(&path)?)?;
    round["workload"]["max_tokens"] = json!(2);
    fs::write(&path, serde_json::to_vec(&round)?)?;
    assert_eq!(report().output()?.status.code(), Some(1));
    fs::remove_file(path)?;
    assert_eq!(report().output()?.status.code(), Some(1));
    Ok(())
}

#[test]
fn offline_capacity_rejects_unbounded_plans() -> Result {
    let dir =
        std::env::temp_dir().join(format!("inferwhy-invalid-capacity-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let summary = dir.join("capacity.json");
    fs::write(
        &summary,
        serde_json::to_vec(
            &json!({"rates":[u32::MAX],"levels":[1],"duration_seconds":u32::MAX,"rounds":2,"targets":{"max_first_ms":1}}),
        )?,
    )?;
    let check = || cli().arg("capacity-report").arg(&dir).output();
    assert_eq!(check()?.status.code(), Some(1));
    fs::File::create(&summary)?.set_len(8 * 1024 * 1024 + 1)?;
    let out = check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("8 MiB"));
    fs::remove_dir_all(dir)?;
    Ok(())
}

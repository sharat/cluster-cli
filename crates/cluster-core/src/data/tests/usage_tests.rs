use super::*;
use crate::data::collector::build_pods;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const HASH: &str = "7d9f8b6c54";

type Reply = fn(&str) -> (u16, String);

/// One Deployment pod `api` requesting 500m / 256Mi.
fn pods(top: &str) -> Vec<PodInfo> {
    let item = json!({
        "metadata": {
            "name": format!("api-{HASH}-x2k4v"),
            "namespace": "default",
            "labels": {"pod-template-hash": HASH},
            "ownerReferences": [
                {"kind": "ReplicaSet", "name": format!("api-{HASH}"), "controller": true}
            ]
        },
        "spec": {"containers": [
            {"name": "app", "resources": {"requests": {"cpu": "500m", "memory": "256Mi"}}}
        ]},
        "status": {"phase": "Running"}
    });
    build_pods([&item], top, "default")
}

fn low_sample() -> Vec<PodInfo> {
    pods(&format!("api-{HASH}-x2k4v 10m 200Mi"))
}

fn settings(url: &str, token_env: Option<&str>) -> Settings {
    let config = PrometheusConfig {
        url: Some(url.to_string()),
        token_env: token_env.map(str::to_string),
        timeout_secs: 5,
        ..Default::default()
    };
    prometheus::resolve(&config, Overrides::default(), None).unwrap().unwrap()
}

/// A minimal HTTP server: answers every request with `reply(request)` and
/// records the request heads.
async fn serve(
    reply: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (log, reply) = (log.clone(), reply.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buffer[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let (status, body) = reply(&request);
                log.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nlocation: /elsewhere\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (url, seen)
}

fn vector(value: f64) -> String {
    let result: Value = json!([{
        "metric": {"namespace": "default", "pod": format!("api-{HASH}-x2k4v"), "container": "app"},
        "value": [1, value.to_string()]
    }]);
    json!({"status": "success", "data": {"resultType": "vector", "result": result}}).to_string()
}

/// p95: 400m CPU and 200Mi; max: 600m and 220Mi.
fn answer(request: &str) -> (u16, String) {
    let line = request.lines().next().unwrap_or("");
    let value = match () {
        () if line.contains("buildinfo") => return (200, "{}".to_string()),
        () if line.contains("max_over_time") && line.contains("cpu") => 0.6,
        () if line.contains("max_over_time") => 220.0 * 1_048_576.0,
        () if line.contains("cpu") => 0.4,
        () => 200.0 * 1_048_576.0,
    };
    (200, vector(value))
}

#[tokio::test]
async fn a_high_percentile_clears_the_over_provisioned_flag() {
    let pods = low_sample();
    let sample = assess("default", &pods, choose_usage(None, "default", &pods, |_| None).await);
    assert_eq!(sample.workloads()[0].verdict, SizingVerdict::OverProvisioned);

    let (url, seen) = serve(answer).await;
    let settings = settings(&url, Some("PROM_TOKEN"));
    let env = |_: &str| Some("s3cret".to_string());
    let usage = choose_usage(Some(&settings), "default", &pods, env).await;
    assert_eq!(usage.fallback_reason, None);
    let result = assess("default", &pods, usage);
    let workload = &result.workloads()[0];
    assert_eq!(workload.verdict, SizingVerdict::Ok);
    assert_eq!((workload.cpu.usage, workload.memory.usage), (400, 200));
    assert_eq!(result.max_usage(workload), Some((600, 220)));

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for request in requests.iter() {
        assert!(request.starts_with("GET /api/v1/"), "{request}");
        assert!(request.contains("authorization: Bearer s3cret"));
    }
}

#[tokio::test]
async fn failures_fall_back_to_kubectl_top_with_a_reason() {
    let pods = low_sample();
    let cases: [(Reply, &str); 4] = [
        (|_| (401, "s3cret is not valid".to_string()), "401"),
        (|_| (302, String::new()), "302"),
        (
            |request| {
                if request.contains("buildinfo") {
                    (404, String::new())
                } else {
                    let body = r#"{"status":"success","data":{"resultType":"vector","result":[]}}"#;
                    (200, body.to_string())
                }
            },
            "container_cpu_usage_seconds_total",
        ),
        (
            |request| {
                if request.contains("buildinfo") {
                    (200, "{}".to_string())
                } else {
                    let body = r#"{"status":"error","errorType":"execution","error":"s3cret"}"#;
                    (422, body.to_string())
                }
            },
            "<redacted>",
        ),
    ];
    for (reply, expected) in cases {
        let (url, seen) = serve(reply).await;
        let settings = settings(&url, Some("PROM_TOKEN"));
        let env = |_: &str| Some("s3cret".to_string());
        let usage = choose_usage(Some(&settings), "default", &pods, env).await;
        assert_eq!(usage.source, UsageSource::KubectlTopPeak);
        let reason = usage.fallback_reason.clone().unwrap();
        assert!(reason.starts_with("Prometheus unavailable:"), "{reason}");
        assert!(reason.contains(expected), "{reason}");
        assert!(!reason.contains("s3cret"), "{reason}");
        assert_eq!(usage.pods.len(), 1);
        assert!(!seen.lock().unwrap().iter().any(|r| r.contains("/elsewhere")));
    }
}

#[tokio::test]
async fn unreachable_server_and_missing_token_fall_back() {
    let pods = low_sample();
    // Nothing listens on port 1.
    let unreachable = settings("http://127.0.0.1:1", None);
    let usage = choose_usage(Some(&unreachable), "default", &pods, |_| None).await;
    assert!(usage.fallback_reason.unwrap().starts_with("Prometheus unavailable:"));

    let (url, seen) = serve(answer).await;
    let no_token = settings(&url, Some("PROM_TOKEN"));
    let usage = choose_usage(Some(&no_token), "default", &pods, |_| None).await;
    assert!(usage.fallback_reason.unwrap().contains("PROM_TOKEN"));
    assert!(seen.lock().unwrap().is_empty(), "no unauthenticated request");
}

#[tokio::test]
async fn report_has_a_stable_shape() {
    let pods = low_sample();
    let usage = choose_usage(None, "default", &pods, |_| None).await;
    let json = serde_json::to_value(assess("default", &pods, usage).report()).unwrap();
    assert_eq!(
        json["usage_source"],
        json!({"kind": "kubectl_top", "window": null, "percentile": null,
               "fallback_reason": "no Prometheus URL configured"})
    );
    assert_eq!(
        json["workloads"][0],
        json!({
            "kind": "Deployment", "name": "api", "namespace": "default",
            "pods": 1, "measured_pods": 1, "verdict": "over_provisioned",
            "requests": {"cpu_millicores": 500, "memory_mb": 256},
            "usage": {"cpu_millicores": 10, "memory_mb": 200},
            "max_usage": null,
            "suggestion": {"cpu_millicores": 20, "memory_mb": null},
            "at_limit": {"cpu": false, "memory": false}
        })
    );
    assert_eq!(json["summary"]["reclaimable"]["cpu_millicores"], 480);
}

#[test]
fn unmeasured_workloads_report_null_usage() {
    let pods = pods("");
    let usage = kubectl_top(&pods, "x".to_string());
    let report = assess("default", &pods, usage).report();
    assert_eq!(report.workloads[0].verdict, "no_metrics");
    assert!(report.workloads[0].usage.is_none());
}

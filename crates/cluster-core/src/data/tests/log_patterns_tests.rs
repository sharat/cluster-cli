use super::*;

fn mine(lines: &[&str]) -> Vec<LogPattern> {
    let mut miner = Miner::new();
    for line in lines {
        miner.add(None, line);
    }
    miner.finish(None, None).patterns
}

#[test]
fn variables_are_masked_across_line_formats() {
    let cases = [
        // timestamps
        ("at 2026-01-02T03:04:05.123456Z done", "at <*> done"),
        ("2026-01-02 03:04:05,123 started", "<*> <*> started"),
        ("2026/01/02 03:04:05 started", "<*> <*> started"),
        // ids
        ("user 550e8400-e29b-41d4-a716-446655440000 left", "user <*> left"),
        ("commit 9fceb02d0ae598e9 pushed", "commit <*> pushed"),
        ("request req_8f3kd92ms1x done", "request req_<*> done"),
        ("request 8f3kd92ms1x done", "request <*> done"),
        ("the deadbeef effaced facade", "the deadbeef effaced facade"),
        // network
        ("dial 10.0.0.12:5432 refused", "dial <*> refused"),
        ("from 192.168.1.1, again", "from <*>, again"),
        ("listen [::1]:8080", "listen [<*>"),
        ("peer fe80::1ff:fe23:4567:890a up", "peer <*> up"),
        ("connect redis:6379 failed", "connect redis:<*> failed"),
        // durations, sizes, numbers
        ("took 12ms and 3.4s then 1h2m3s", "took <*> and <*> then <*>"),
        ("used 512Mi (83%) after 17 tries", "used <*> (<*>) after <*> tries"),
        ("offset -42 at 0x1f", "offset <*> at <*>"),
        // quoted strings and paths
        ("cannot open \"a b.txt\": denied", "cannot open <*>: denied"),
        ("can't open 'x y' now", "can't open <*> now"),
        ("GET /api/users/123/orders?page=2 200", "GET /api/users/<*>/orders?page=<*> <*>"),
        ("read /var/log/app-2026.log", "read /var/log/app-<*>.log"),
        ("main.go:42 worker_7 HTTP/1.1", "main.go:<*> worker_<*> HTTP/<*>"),
        // pod names, but not ordinary hyphenated words
        ("pod api-7d9f8b6c5-x2kqp evicted", "pod api-<*> evicted"),
        ("pod node-agent-qz7lm evicted", "pod node-agent-<*> evicted"),
        ("read-timeout while-loading", "read-timeout while-loading"),
        // klog
        (
            "E0102 15:04:05.000000 1 reflector.go:138] failed",
            "E<*> <*> <*> reflector.go:<*>] failed",
        ),
        // nginx access log
        (
            "10.1.2.3 - - [10/Oct/2026:13:55:36 +0000] \"GET /users/42 HTTP/1.1\" 200 2326 \"-\" \"curl/8.1\"",
            "<*> - - [<*> <*>] GET /users/<*> HTTP/<*> <*> <*> <*> <*>",
        ),
        // logfmt
        (
            "level=error msg=\"user 42 not found\" id=9 dur=3ms",
            "level=error msg=user <*> not found id=<*> dur=<*>",
        ),
        // Go panic, Java stack trace, Rust tracing
        (
            "panic: runtime error: index out of range [5] with length 3",
            "panic: runtime error: index out of range [<*>] with length <*>",
        ),
        (
            "java.lang.IllegalStateException: pool 3 exhausted",
            "java.lang.IllegalStateException: pool <*> exhausted",
        ),
        (
            "\u{1b}[2m2026-01-02T03:04:05Z\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m app::db: retry attempt=3",
            "<*> ERROR app::db: retry attempt=<*>",
        ),
        // JSON keeps the message and masks other values
        (
            r#"{"level":"error","time":"2026-01-02T03:04:05Z","msg":"order 17 failed","order":17,"error":"timeout after 3s"}"#,
            "level=error msg=order <*> failed error=timeout after <*> order=<*>",
        ),
        (
            r#"{"timestamp":"x","level":"INFO","fields":{"message":"served 3 rows"},"target":"api"}"#,
            "level=info msg=served <*> rows target=api",
        ),
    ];
    for (line, expected) in cases {
        assert_eq!(mask_line(line), expected, "{line}");
    }
}

#[test]
fn levels_are_detected_in_common_formats() {
    use LogLevel::*;
    for (line, level) in [
        (r#"{"level":"error","msg":"x"}"#, Error),
        (r#"{"severity":"WARNING"}"#, Warn),
        (r#"{"level":30,"msg":"pino"}"#, Info),
        (r#"{"msg":"no level"}"#, Unknown),
        ("ts=1 level=warn msg=x", Warn),
        ("level=\"debug\" x", Debug),
        ("E0102 15:04:05.000000 1 x.go:1] boom", Error),
        ("W0102 15:04:05.000000 1 x.go:1] hmm", Warn),
        ("2026-01-02 03:04:05 ERROR boom", Error),
        ("2026-01-02 03:04:05 [error] 7#7: boom", Error),
        ("2026-01-02T03:04:05Z  INFO app: ok", Info),
        ("panic: nil map", Error),
        ("thread 'main' panicked at src/main.rs:1:1:", Error),
        ("Exception in thread \"main\" java.lang.Error", Error),
        ("java.io.IOException: broken pipe", Error),
        ("no errors found", Unknown),
        ("GET /error 200", Unknown),
    ] {
        assert_eq!(level_of(line), level, "{line}");
    }
}

#[test]
fn lines_differing_only_in_variables_share_a_template() {
    let patterns = mine(&[
        "INFO handled request id=1001 in 12ms",
        "INFO handled request id=1002 in 7ms",
        "INFO user alice signed in from 10.0.0.1 ok today",
        "INFO user bob signed in from 10.0.0.2 ok today",
        "INFO connected to database",
        "INFO connected to cache",
    ]);
    let templates: Vec<(&str, u64)> =
        patterns.iter().map(|p| (p.template.as_str(), p.count)).collect();
    assert_eq!(
        templates,
        [
            ("INFO handled request id=<*> in <*>", 2),
            ("INFO user <*> signed in from <*> ok today", 2),
            ("INFO connected to database", 1),
            ("INFO connected to cache", 1),
        ]
    );
}

#[test]
fn shared_placeholders_do_not_merge_different_messages() {
    let patterns = mine(&[
        r#"{"level":"info","msg":"request started","a":1,"b":2,"c":3,"d":4,"e":5}"#,
        r#"{"level":"info","msg":"request finished","a":1,"b":2,"c":3,"d":4,"e":5}"#,
        "ERROR 1 2 3 4 5 6 disk full",
        "WARN 1 2 3 4 5 6 disk full",
    ]);
    assert_eq!(patterns.len(), 4);
}

#[test]
fn examples_keep_the_first_and_latest_line() {
    let patterns = mine(&["job 1 done", "job 2 done", "job 3 done"]);
    let lines: Vec<&str> = patterns[0].examples.iter().map(|e| e.line.as_str()).collect();
    assert_eq!(lines, ["job 1 done", "job 3 done"]);
    let long = mine(&[&"é".repeat(1000)]);
    assert_eq!(long[0].examples[0].line.chars().count(), MAX_EXAMPLE_CHARS);
}

#[test]
fn new_patterns_need_a_baseline_and_rank_errors_first() {
    let lines = [
        "2026-01-01T10:00:00.000000001Z INFO tick 1",
        "2026-01-01T10:00:01Z INFO tick 2",
        "2026-01-01T10:00:02Z INFO tick 3",
        "2026-01-01T10:00:03Z ERROR old failure",
        "2026-01-01T12:00:00Z ERROR new failure in payments",
        "2026-01-01T12:00:01Z INFO new feature enabled",
        "2026-01-01T12:00:02Z ERROR old failure",
    ];
    let mine_since = |lines: &[&str]| {
        let mut miner = Miner::new();
        for line in lines {
            miner.add(Some("p"), line);
        }
        let cutoff = parse_rfc3339("2026-01-01T11:00:00Z").unwrap();
        miner.finish(Some(cutoff), None)
    };

    let mined = mine_since(&lines);
    assert_eq!(mined.baseline_lines, 4);
    let order: Vec<(&str, bool)> =
        mined.patterns.iter().map(|p| (p.template.as_str(), p.new)).collect();
    assert_eq!(
        order,
        [
            ("ERROR new failure in payments", true),
            ("ERROR old failure", false),
            ("INFO tick <*>", false),
            ("INFO new feature enabled", true),
        ]
    );
    let old = &mined.patterns[1];
    assert_eq!(old.first_seen.unwrap().to_string(), "2026-01-01T10:00:03Z");
    assert_eq!(old.last_seen.unwrap().to_string(), "2026-01-01T12:00:02Z");

    // Without any line before the cutoff nothing can be called new.
    let mined = mine_since(&lines[4..]);
    assert_eq!(mined.baseline_lines, 0);
    assert!(mined.patterns.iter().all(|p| !p.new));
}

#[test]
fn cutoffs_parse_as_rfc3339_or_duration() {
    let now = parse_rfc3339("2026-01-02T12:00:00Z").unwrap();
    let at = |v: &str| parse_since(v, now).map(|t| t.to_string());
    assert_eq!(at("15m").unwrap(), "2026-01-02T11:45:00Z");
    assert_eq!(at("1d1h30m5s").unwrap(), "2026-01-01T10:29:55Z");
    assert_eq!(at("2026-01-01T01:00:00+01:00").unwrap(), "2026-01-01T00:00:00Z");
    for bad in ["", "15", "m", "3w", "1h30", "yesterday", "99999999999999999d"] {
        assert!(at(bad).is_err(), "{bad}");
    }
}

const ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

#[test]
fn trace_ids_are_found_in_common_formats() {
    let upper = ID.to_ascii_uppercase();
    for line in [
        format!("traceparent: 00-{ID}-00f067aa0ba902b7-01"),
        format!("header=00-{ID}-00f067aa0ba902b7-01 accepted"),
        format!(r#"{{"trace_id":"{ID}"}}"#),
        format!(r#"{{"traceId": "{upper}"}}"#),
        format!(r#"{{"msg":"{{\"trace-id\":\"{ID}\"}}"}}"#),
        format!("level=info trace_id={ID} span_id=00f067aa0ba902b7"),
        format!("otelTraceID={ID}"),
        format!("trace.id=\"{ID}\""),
    ] {
        assert_eq!(extract_trace_id(&line).as_deref(), Some(ID), "{line}");
    }
    let zero = "0".repeat(32);
    for line in [
        format!("request {ID} done"),
        format!("trace_id={zero}"),
        format!("trace_id={ID}ff"),
        "trace_id=abc123".to_string(),
        "stack trace identifies the problem".to_string(),
        format!("00-{ID}-00f067aa0ba902b7"),
        "trace".to_string(),
    ] {
        assert_eq!(extract_trace_id(&line), None, "{line}");
    }
}

#[test]
fn trace_links_need_the_placeholder_and_are_encoded() {
    assert!(TraceLinker::new("https://grafana.example.com/explore").is_err());
    let linker = TraceLinker::new("https://t.example.com/?q={trace_id}&x={trace_id}").unwrap();
    assert_eq!(linker.url("a b/&"), "https://t.example.com/?q=a%20b%2F%26&x=a%20b%2F%26");

    let mut miner = Miner::new();
    miner.add(None, &format!("ERROR failed trace_id={ID}"));
    miner.add(None, "ERROR failed trace_id=none");
    let patterns = miner.finish(None, Some(&linker)).patterns;
    let url = format!("https://t.example.com/?q={ID}&x={ID}");
    let with_trace = patterns.iter().find(|p| !p.trace_ids.is_empty()).unwrap();
    assert_eq!(with_trace.trace_url.as_deref(), Some(url.as_str()));
    assert_eq!(with_trace.examples[0].trace_url.as_deref(), Some(url.as_str()));
}

#[test]
fn config_table_is_optional() {
    let config: crate::config::Config = toml::from_str(
        "namespace = \"a\"\n[logs]\ntrace_url_template = \"https://t/{trace_id}\"\n",
    )
    .unwrap();
    assert_eq!(config.logs.trace_url_template.as_deref(), Some("https://t/{trace_id}"));
    assert!(crate::config::Config::default().logs.trace_url_template.is_none());
}

#[test]
fn ten_thousand_lines_are_mined_quickly() {
    let lines: Vec<String> = (0..10_000)
        .map(|i| match i % 4 {
            0 => format!("2026-01-01T00:00:00.{i:09}Z INFO handled request id={i} in {i}ms"),
            1 => format!(
                r#"2026-01-01T00:00:00Z {{"level":"warn","msg":"slow query {i}","ms":{i}}}"#
            ),
            2 => format!("ERROR upstream 10.0.{}.{}:80 refused trace_id={i:032x}", i % 250, i % 99),
            _ => format!("unique word{} appears here number {i}", ["a", "b", "c"][i % 3]),
        })
        .collect();
    let started = std::time::Instant::now();
    let mut miner = Miner::new();
    for line in &lines {
        miner.add(Some("pod"), line);
    }
    let mined = miner.finish(None, None);
    let elapsed = started.elapsed();
    eprintln!(
        "mined {} lines into {} patterns in {elapsed:?}",
        mined.total_lines,
        mined.patterns.len()
    );
    assert_eq!(mined.total_lines, 10_000);
    assert!(mined.patterns.len() < 20);
    assert!(elapsed.as_secs() < 5, "{elapsed:?}");
}

/// Lines as written by kube-controller-manager.
#[test]
fn klog_keeps_the_message_and_masks_the_date() {
    assert_eq!(
        mask_line(
            r#"E1230 10:19:22.123456       1 horizontal.go:275] "Unhandled Error" err="failed to query scale: Unauthorized" logger="UnhandledError""#
        ),
        "E<*> <*> <*> horizontal.go:<*>] Unhandled Error err=failed to query scale: Unauthorized logger=<*>"
    );
    // Only the message is kept: later quoted values stay masked.
    assert_eq!(
        mask_line(
            r#"I1230 10:19:22.123456 1 replica_set.go:9] "Synced" "shop/api-1" key="shop/api""#
        ),
        "I<*> <*> <*> replica_set.go:<*>] Synced <*> key=<*>"
    );
    // Not klog: a word that merely looks like the header, or a quoted value.
    assert_eq!(mask_line("E1230 is the part number"), "E1230 is the part number");
}

#[test]
fn a_klog_error_is_not_new_after_midnight() {
    let mut miner = Miner::new();
    miner.add(None, r#"2026-12-30T23:59:59Z E1230 23:59:59.000001 1 hpa.go:275] "Unhandled Error" err="no metrics""#);
    miner.add(None, r#"2026-12-31T00:00:05Z E1231 00:00:05.000001 1 hpa.go:275] "Unhandled Error" err="no metrics""#);
    // Same file, different message: a pattern of its own.
    miner.add(None, r#"2026-12-31T00:00:06Z E1231 00:00:06.000001 1 hpa.go:310] "Scale target missing" err="not found""#);
    let mined = miner.finish(Some("2026-12-31T00:00:00Z".parse().unwrap()), None);
    let seen: Vec<_> = mined.patterns.iter().map(|p| (p.count, p.new)).collect();
    assert_eq!(seen, [(1, true), (2, false)], "{:?}", mined.patterns);
}

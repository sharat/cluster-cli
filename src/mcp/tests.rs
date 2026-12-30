use super::*;

#[tokio::test]
async fn namespaced_tools_reject_invalid_namespace_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for tool in [
        "get_cluster_health",
        "list_incidents",
        "list_pods",
        "describe_pod",
        "explain_pod",
        "get_logs",
        "list_nodes",
        "get_costs",
        "log_patterns",
        "get_rightsizing",
    ] {
        for namespace in [json!("*"), json!("-option"), json!("a b"), json!(null), json!(17)] {
            let args = json!({"namespace": namespace, "pod_name": "valid-pod"});
            let error = server.handle_call_tool(tool, &args).await.unwrap_err();
            assert!(error.to_string().starts_with("namespace must be"), "{tool}: {error}");
        }
    }
}

#[tokio::test]
async fn pod_tools_reject_invalid_pod_identifiers_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for tool in ["describe_pod", "explain_pod", "get_logs"] {
        for name in [json!("-flag"), json!("deployment/name"), json!("a=b"), json!(null)] {
            let args = json!({"pod_name": name});
            let error = server.handle_call_tool(tool, &args).await.unwrap_err();
            assert!(error.to_string().starts_with("pod_name must be"), "{tool}: {error}");
        }
    }
}

#[tokio::test]
async fn get_logs_rejects_invalid_container_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for container in [json!(""), json!("a.b"), json!("-flag"), json!(true)] {
        let args = json!({"pod_name": "valid-pod", "container": container});
        let error = server.handle_call_tool("get_logs", &args).await.unwrap_err();
        assert!(error.to_string().starts_with("container must be"), "{error}");
    }
}

#[tokio::test]
async fn configured_namespace_is_validated_before_dispatch() {
    let server = ClusterMcpServer::new(Config { namespace: "*".into(), ..Config::default() });
    let error = server.handle_call_tool("list_pods", &json!({})).await.unwrap_err();
    assert!(error.to_string().starts_with("namespace must be"), "{error}");
}

#[tokio::test]
async fn get_logs_rejects_invalid_tail_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for tail in
        [json!(-1), json!(0), json!(10001), json!(u64::MAX), json!(1.0), json!("2"), json!(null)]
    {
        let args = json!({"pod_name": "valid-pod", "tail": tail});
        let error = server.handle_call_tool("get_logs", &args).await.unwrap_err();
        assert!(error.to_string().starts_with("tail must be an integer"), "{error}");
    }
}

#[test]
fn get_logs_tail_defaults_only_when_omitted_and_includes_endpoints() {
    assert_eq!(log_tail(&json!({})).unwrap(), 100);
    assert_eq!(log_tail(&json!({"tail": 1})).unwrap(), 1);
    assert_eq!(log_tail(&json!({"tail": 10000})).unwrap(), 10_000);
}

#[tokio::test]
async fn oversized_request_is_rejected_and_next_exact_limit_request_is_served() {
    let server = ClusterMcpServer::new(Config::default());
    let request = br#"{"jsonrpc":"2.0","id":17,"method":"initialize"}"#;
    let mut input = request.to_vec();
    input.resize(2 * MAX_REQUEST_BYTES, b' ');
    input.push(b'\n');
    input.extend_from_slice(request);
    input.resize(3 * MAX_REQUEST_BYTES + 1, b' ');
    input.push(b'\n');
    let input = io::BufReader::with_capacity(127, input.as_slice());
    let mut output = Vec::new();

    serve(&server, input, &mut output).await.unwrap();

    let text = String::from_utf8(output).unwrap();
    let responses: Vec<Value> =
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["error"]["code"], -32600);
    assert!(responses[0]["id"].is_null());
    assert_eq!(responses[1]["id"], 17);
    assert_eq!(responses[1]["result"]["serverInfo"]["name"], MCP_SERVER_NAME);
}

#[test]
fn oversized_unterminated_request_never_exceeds_the_buffer_limit() {
    let input = vec![b'x'; MAX_REQUEST_BYTES + 1];
    let mut input = io::BufReader::with_capacity(31, input.as_slice());
    let mut line = Vec::new();
    assert!(matches!(read_request_line(&mut input, &mut line).unwrap(), RequestLine::TooLarge));
    assert!(line.len() <= MAX_REQUEST_BYTES);
    assert!(matches!(read_request_line(&mut input, &mut line).unwrap(), RequestLine::Eof));
}

#[test]
fn tool_text_rejects_oversized_inner_json() {
    let result = tool_text(&"x".repeat(MAX_RESPONSE_BYTES));
    assert_eq!(result.unwrap_err().to_string(), response_size_error());
}

#[test]
fn outbound_limit_counts_json_escaping_and_writes_only_an_error_frame() {
    let response = JsonRpcResponse {
        jsonrpc: "2.0".into(),
        id: Some(json!(31)),
        result: Some(json!("\n".repeat(MAX_RESPONSE_BYTES / 2))),
        error: None,
    };
    let mut output = Vec::new();
    write_response(&mut output, response).unwrap();

    assert!(output.len() <= MAX_RESPONSE_BYTES + 1);
    assert!(output.ends_with(b"\n"));
    let error: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(error["id"], 31);
    assert_eq!(error["error"]["message"], response_size_error());
    assert!(error.get("result").is_none());
}

#[test]
fn verify_rollout_durations_are_bounded() {
    let options = verify_arguments(&json!({
        "kind": "deployment", "name": "api",
        "timeout_seconds": 3600, "settle_seconds": 600
    }))
    .unwrap();
    assert_eq!((options.timeout.as_secs(), options.settle.as_secs()), (120, 30));

    let options = verify_arguments(&json!({"kind": "sts", "name": "db"})).unwrap();
    assert_eq!((options.timeout.as_secs(), options.settle.as_secs()), (60, 15));
    assert_eq!(options.fail_on, FailOn::Critical);
}

#[test]
fn verify_rollout_rejects_bad_arguments() {
    for arguments in [
        json!({"name": "api"}),
        json!({"kind": "pod", "name": "api"}),
        json!({"kind": "deployment", "name": "--all"}),
        json!({"kind": "deployment", "name": "api", "fail_on": "never"}),
    ] {
        assert!(verify_arguments(&arguments).is_err(), "{arguments}");
    }
}

#[tokio::test]
async fn get_rightsizing_rejects_bad_arguments_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for (arguments, expected) in [
        (json!({"percentile": "0.95"}), "percentile must be a number"),
        (json!({"percentile": null}), "percentile must be a number"),
        (json!({"percentile": 95}), "invalid percentile"),
        (json!({"window": 7}), "window must be a string"),
        (json!({"window": "7d]) or vector(1"}), "invalid window"),
    ] {
        let error = server.handle_call_tool("get_rightsizing", &arguments).await.unwrap_err();
        assert!(error.to_string().starts_with(expected), "{arguments}: {error}");
    }
}

#[test]
fn get_rightsizing_is_listed_and_takes_no_url() {
    let tools = ClusterMcpServer::new(Config::default()).handle_list_tools();
    let tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "get_rightsizing")
        .unwrap();
    let properties = tool["inputSchema"]["properties"].as_object().unwrap();
    let names: Vec<&str> = properties.keys().map(String::as_str).collect();
    assert_eq!(names, ["namespace", "percentile", "window"]);
}

/// Feed `messages` to the server loop and collect what it writes back.
async fn exchange(messages: &[&str]) -> Vec<Value> {
    let input = messages.join("\n");
    let mut output = Vec::new();
    let server = ClusterMcpServer::new(Config::default());
    serve(&server, input.as_bytes(), &mut output).await.unwrap();
    let output = String::from_utf8(output).unwrap();
    output.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[tokio::test]
async fn notifications_get_no_response() {
    let responses = exchange(&[
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/unknown"}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
    ])
    .await;
    assert_eq!(responses, [json!({"jsonrpc": "2.0", "id": 7, "result": {}})]);
}

#[tokio::test]
async fn unknown_methods_are_method_not_found() {
    let responses = exchange(&[
        r#"{"jsonrpc":"2.0","id":"a","method":"resources/list"}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
    ])
    .await;
    assert_eq!(responses[0]["error"]["code"], -32601);
    assert_eq!(responses[0]["id"], "a");
    assert!(responses[0].get("result").is_none());
    assert_eq!(responses[1], json!({"jsonrpc": "2.0", "id": null, "result": {}}));
}

#[tokio::test]
async fn get_costs_rejects_invalid_grouping_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for by in [json!("node"), json!("label="), json!(7)] {
        let args = json!({"by": by});
        let error = server.handle_call_tool("get_costs", &args).await.unwrap_err().to_string();
        assert!(
            error.contains("expected `namespace`") || error == "by must be a string",
            "{error}"
        );
    }
}

#[tokio::test]
async fn log_patterns_applies_the_get_logs_bounds_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for (args, message) in [
        (json!({"pod_name": "-flag"}), "pod_name must be"),
        (json!({"pod_name": "deployment/name"}), "pod_name must be"),
        (json!({"pod_name": "valid-pod", "container": "-flag"}), "container must be"),
        (json!({"workload": "deploy/api", "container": "a.b"}), "container must be"),
        (json!({"workload": "deploy/--all"}), "invalid workload name"),
        (json!({"pod_name": "valid-pod", "tail": 0}), "tail must be an integer"),
        (json!({"workload": "deploy/api", "tail": 10001}), "tail must be an integer"),
        (json!({"pod_name": "valid-pod", "top": 51}), "top must be an integer"),
    ] {
        let error = server.handle_call_tool("log_patterns", &args).await.unwrap_err();
        assert!(error.to_string().starts_with(message), "{args}: {error}");
    }
}

#[tokio::test]
async fn list_deliveries_rejects_bad_arguments_before_dispatch() {
    let server = ClusterMcpServer::new(Config::default());
    for (arguments, expected) in [
        (json!({"namespace": "--all-namespaces"}), "namespace"),
        (json!({"namespace": 7}), "namespace must be a string"),
        (json!({"source": "helmfile"}), "source must be argo, flux or helm"),
        (json!({"source": ["helm"]}), "source must be a string"),
    ] {
        let error = server.handle_call_tool("list_deliveries", &arguments).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{arguments}: {error}");
    }
}

#[test]
fn list_deliveries_is_advertised() {
    let tools = ClusterMcpServer::new(Config::default()).handle_list_tools();
    let names: Vec<&str> =
        tools["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"list_deliveries"), "{names:?}");
    assert!(names.contains(&"verify_rollout"), "{names:?}");
}

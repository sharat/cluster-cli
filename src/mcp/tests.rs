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
        "log_patterns",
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

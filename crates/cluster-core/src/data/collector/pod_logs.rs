use std::io;
use std::process::{Output, Stdio};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

use super::{
    KUBECTL_TIMEOUT, KubectlError, acquire_kubectl_permit, context_override, kubectl_command,
    strip_klog_lines,
};

pub const DEFAULT_LOG_TAIL: u64 = 100;
pub const MIN_LOG_TAIL: u64 = 1;
pub const MAX_LOG_TAIL: u64 = 10_000;
const LOG_STDOUT_LIMIT: usize = 256 * 1024;
/// For logs that are summarized, not returned: [`MAX_LOG_TAIL`] lines of about
/// 400 bytes. At most `workload_logs::MAX_PODS` of these are held at once.
const LOG_SUMMARY_LIMIT: usize = 4 * 1024 * 1024;
const LOG_STDERR_LIMIT: usize = 16 * 1024;

fn is_dns_label(value: &str) -> bool {
    fn is_alphanumeric(byte: u8) -> bool {
        byte.is_ascii_lowercase() || byte.is_ascii_digit()
    }

    let bytes = value.as_bytes();
    bytes.first().is_some_and(|&byte| is_alphanumeric(byte))
        && bytes.last().is_some_and(|&byte| is_alphanumeric(byte))
        && bytes.iter().all(|&byte| is_alphanumeric(byte) || byte == b'-')
}

/// Reject namespace selectors and accept only Kubernetes namespace names.
pub fn validate_namespace(value: &str) -> Result<(), KubectlError> {
    validate_label(value, "namespace")
}

/// Accept only Kubernetes pod names, not resource types, selectors, or flags.
pub fn validate_pod_name(value: &str) -> Result<(), KubectlError> {
    if value.len() <= 253 && value.split('.').all(is_dns_label) {
        Ok(())
    } else {
        Err(KubectlError::new("pod_name must be a lowercase DNS subdomain of 1 to 253 bytes"))
    }
}

fn validate_label(value: &str, field: &str) -> Result<(), KubectlError> {
    if value.len() <= 63 && is_dns_label(value) {
        Ok(())
    } else {
        Err(KubectlError::new(format!("{field} must be a lowercase DNS label of 1 to 63 bytes")))
    }
}

/// A validated request for recent logs from one pod, optionally for one container.
#[derive(Debug)]
pub struct PodLogRequest<'a> {
    namespace: &'a str,
    pod_name: &'a str,
    container: Option<&'a str>,
    tail: u64,
    timestamps: bool,
    stdout_limit: usize,
}

impl<'a> PodLogRequest<'a> {
    /// Validates all identifiers and requires a tail of 1 to 10,000 lines.
    pub fn new(
        namespace: &'a str,
        pod_name: &'a str,
        container: Option<&'a str>,
        tail: u64,
    ) -> Result<Self, KubectlError> {
        validate_namespace(namespace)?;
        validate_pod_name(pod_name)?;
        if let Some(container) = container {
            validate_label(container, "container")?;
        }
        if !(MIN_LOG_TAIL..=MAX_LOG_TAIL).contains(&tail) {
            return Err(KubectlError::new(format!(
                "tail must be an integer from {MIN_LOG_TAIL} to {MAX_LOG_TAIL}"
            )));
        }
        Ok(Self {
            namespace,
            pod_name,
            container,
            tail,
            timestamps: false,
            stdout_limit: LOG_STDOUT_LIMIT,
        })
    }

    /// Read logs to summarize them: every line is prefixed with its RFC 3339
    /// timestamp, and more output is accepted than when it is returned as is.
    pub fn for_summary(mut self) -> Self {
        self.timestamps = true;
        self.stdout_limit = LOG_SUMMARY_LIMIT;
        self
    }

    fn add_args(&self, command: &mut Command) {
        command.arg("logs");
        command.arg(format!("--namespace={}", self.namespace));
        command.arg(format!("--tail={}", self.tail));
        if let Some(container) = self.container {
            command.arg(format!("--container={container}"));
        }
        if self.timestamps {
            command.arg("--timestamps");
        }
        command.args(["--", self.pod_name]);
    }
}

/// Fetch recent pod logs without accepting arbitrary kubectl arguments. Returns
/// an error if either subprocess output stream exceeds its byte limit.
pub async fn fetch_pod_logs(request: PodLogRequest<'_>) -> Result<String, KubectlError> {
    let _permit = acquire_kubectl_permit().await?;
    let mut command = kubectl_command();
    if let Some(context) = context_override() {
        command.arg(format!("--context={context}"));
    }
    request.add_args(&mut command);

    let output = timeout(KUBECTL_TIMEOUT, capture_log_output(command, request.stdout_limit))
        .await
        .map_err(|_| {
            KubectlError::new(format!(
                "kubectl logs timed out after {}s",
                KUBECTL_TIMEOUT.as_secs()
            ))
        })??;
    if !output.status.success() {
        let stderr = strip_klog_lines(&String::from_utf8_lossy(&output.stderr));
        return Err(KubectlError::new(format!("kubectl logs failed: {}", stderr.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn capture_log_output(
    mut command: Command,
    stdout_limit: usize,
) -> Result<Output, KubectlError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| KubectlError::new(format!("Failed to run kubectl logs: {err}")))?;
    let stdout = child.stdout.take().ok_or_else(|| KubectlError::new("Missing log stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| KubectlError::new("Missing log stderr"))?;
    // Read both pipes concurrently so one full pipe cannot stall the other.
    // Returning early or timing out drops and kills the child.
    let (stdout, stderr, status) = tokio::try_join!(
        read_log_pipe(stdout, stdout_limit, "stdout"),
        read_log_pipe(stderr, LOG_STDERR_LIMIT, "stderr"),
        async {
            child
                .wait()
                .await
                .map_err(|err| KubectlError::new(format!("Failed to wait for kubectl logs: {err}")))
        },
    )?;
    Ok(Output { status, stdout, stderr })
}

async fn read_log_pipe(
    pipe: impl AsyncRead + Unpin,
    limit: usize,
    stream: &str,
) -> Result<Vec<u8>, KubectlError> {
    let mut bytes = Vec::new();
    pipe.take(limit as u64 + 1).read_to_end(&mut bytes).await.map_err(|err: io::Error| {
        KubectlError::new(format!("Failed to read kubectl logs {stream}: {err}"))
    })?;
    if bytes.len() > limit {
        return Err(KubectlError::new(format!("kubectl logs {stream} exceeds {limit} bytes")));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_only_the_fixed_pod_log_operation() {
        let mut command = kubectl_command();
        PodLogRequest::new("my-namespace", "my.pod-1", Some("my-container"), MAX_LOG_TAIL)
            .unwrap()
            .add_args(&mut command);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            args,
            [
                "logs",
                "--namespace=my-namespace",
                "--tail=10000",
                "--container=my-container",
                "--",
                "my.pod-1"
            ]
        );
    }

    #[test]
    fn timestamps_are_requested_before_the_pod_name() {
        let mut command = kubectl_command();
        PodLogRequest::new("ns", "pod", None, 1).unwrap().for_summary().add_args(&mut command);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(args, ["logs", "--namespace=ns", "--tail=1", "--timestamps", "--", "pod"]);
    }

    #[test]
    fn only_summaries_may_read_more_than_the_response_limit() {
        let request = PodLogRequest::new("ns", "pod", None, MAX_LOG_TAIL).unwrap();
        assert_eq!(request.stdout_limit, LOG_STDOUT_LIMIT);
        // The timestamps of the largest tail alone are over that limit.
        let timestamps = MAX_LOG_TAIL as usize * "2026-10-14T06:30:15.123456789Z ".len();
        assert!(timestamps > LOG_STDOUT_LIMIT);
        assert!(request.for_summary().stdout_limit > 10 * timestamps);
    }

    #[test]
    fn identifiers_follow_kubernetes_name_rules() {
        for input in [
            "",
            "Has-uppercase",
            "-leading",
            "trailing-",
            "space here",
            "a/b",
            "*",
            "a=b",
            "ü",
            "a\0b",
        ] {
            assert!(validate_pod_name(input).is_err(), "{input:?}");
            assert!(validate_namespace(input).is_err(), "{input:?}");
            assert!(PodLogRequest::new("ns", "pod", Some(input), 1).is_err(), "{input:?}");
        }
        for input in [".pod", "pod.", "pod..name", "pod.-name"] {
            assert!(validate_pod_name(input).is_err(), "{input:?}");
        }
        assert!(validate_namespace("a.b").is_err());
        assert!(validate_namespace(&"a".repeat(63)).is_ok());
        assert!(validate_namespace(&"a".repeat(64)).is_err());
        assert!(validate_pod_name(&"a".repeat(253)).is_ok());
        assert!(validate_pod_name(&"a".repeat(254)).is_err());
    }

    #[test]
    fn typed_operation_rejects_out_of_range_tail() {
        for tail in [0, MAX_LOG_TAIL + 1, u64::MAX] {
            assert!(PodLogRequest::new("ns", "pod", None, tail).is_err());
        }
    }

    #[tokio::test]
    async fn log_pipe_accepts_exactly_the_limit() {
        assert_eq!(read_log_pipe(&b"1234"[..], 4, "stdout").await.unwrap(), b"1234");
    }

    #[tokio::test]
    async fn log_pipe_rejects_output_over_the_limit() {
        assert_eq!(
            read_log_pipe(&b"12345"[..], 4, "stderr").await.unwrap_err().to_string(),
            "kubectl logs stderr exceeds 4 bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subprocess_capture_enforces_limits_on_both_pipes() {
        for (stdout_limit, limit, stream, redirect) in [
            (LOG_STDOUT_LIMIT, LOG_STDOUT_LIMIT, "stdout", ""),
            (LOG_SUMMARY_LIMIT, LOG_SUMMARY_LIMIT, "stdout", ""),
            (LOG_SUMMARY_LIMIT, LOG_STDERR_LIMIT, "stderr", " >&2"),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("exec head -c {} /dev/zero{redirect}", limit + 1)]);
            let err = timeout(
                std::time::Duration::from_secs(5),
                capture_log_output(command, stdout_limit),
            )
            .await
            .expect("subprocess capture must not stall")
            .unwrap_err();
            assert_eq!(err.to_string(), format!("kubectl logs {stream} exceeds {limit} bytes"));
        }
    }
}

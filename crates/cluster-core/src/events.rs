use crate::data::delivery::DeliverySnapshot;
use crate::data::models::{ClusterSnapshot, ConnectionIssue, NamespaceSummary};

#[derive(Debug)]
pub enum AppEvent {
    Data(DataEvent),
}

#[derive(Debug)]
pub enum DataEvent {
    Refreshed(ClusterSnapshot),
    LogLine {
        stream_id: u64,
        line: String,
    },
    LogStreamError {
        stream_id: u64,
        message: String,
    },
    Error(String),
    ConnectionState(Option<ConnectionIssue>),
    Namespaces(Vec<NamespaceSummary>),
    ExportResult {
        message: String,
    },
    /// Delivery state for the namespace it was requested with.
    Delivery {
        namespace: String,
        snapshot: Box<DeliverySnapshot>,
    },
}

#[derive(Debug)]
pub enum FetchCommand {
    RefreshAll {
        namespace: String,
    },
    UpdateRefreshInterval {
        namespace: String,
        interval_secs: u64,
    },
    StartLogStream {
        stream_id: u64,
        pod: String,
        namespace: String,
        container: Option<String>,
        previous: bool,
    },
    StopLogStream,
    /// Fetch delivery state now and keep it fresh on the refresh interval.
    WatchDelivery {
        namespace: String,
    },
    StopDelivery,
    FetchNamespaces,
    ExportPods {
        cluster_name: Option<String>,
        namespace: String,
        path: String,
    },
    ExportLogs {
        path: String,
        lines: Vec<String>,
    },
}

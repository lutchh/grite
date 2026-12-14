//! IPC request and response message types
//!
//! These types define the wire format for daemon communication.
//! Wire format is rkyv-serialized, but JSON is used for lock files.

use rkyv::{Archive, Deserialize, Serialize};
use serde::{Deserialize as SerdeDeserialize, Serialize as SerdeSerialize};

use crate::IPC_SCHEMA_VERSION;

/// IPC request envelope
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(derive(Debug))]
pub struct IpcRequest {
    /// Schema version for compatibility checking
    pub ipc_schema_version: u32,
    /// Unique request ID for correlation
    pub request_id: String,
    /// Repository root path
    pub repo_root: String,
    /// Actor ID (hex-encoded 16 bytes)
    pub actor_id: String,
    /// Data directory path
    pub data_dir: String,
    /// The command to execute
    pub command: IpcCommand,
}

impl IpcRequest {
    /// Create a new request with the current schema version
    pub fn new(
        request_id: String,
        repo_root: String,
        actor_id: String,
        data_dir: String,
        command: IpcCommand,
    ) -> Self {
        Self {
            ipc_schema_version: IPC_SCHEMA_VERSION,
            request_id,
            repo_root,
            actor_id,
            data_dir,
            command,
        }
    }
}

/// IPC response envelope
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(derive(Debug))]
pub struct IpcResponse {
    /// Schema version (must match request)
    pub ipc_schema_version: u32,
    /// Request ID for correlation
    pub request_id: String,
    /// Whether the request succeeded
    pub ok: bool,
    /// Response data: the JSON `data` payload of the CLI envelope
    /// (`docs/cli-json.md`), exactly as a local run would produce it
    pub data: Option<String>,
    /// Error details if ok=false
    pub error: Option<IpcErrorPayload>,
    /// Non-fatal warnings the CLI prints to stderr (e.g. lock warnings)
    pub warnings: Vec<String>,
}

impl IpcResponse {
    /// Create a successful response
    pub fn success(request_id: String, data: Option<String>) -> Self {
        Self {
            ipc_schema_version: IPC_SCHEMA_VERSION,
            request_id,
            ok: true,
            data,
            error: None,
            warnings: Vec::new(),
        }
    }

    /// Attach warnings to a response
    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }

    /// Create an error response for a daemon-level failure (version
    /// mismatch, worker unavailable, timeout...). These are reported to the
    /// user as `ipc_error`; `code` is kept in the message for diagnosis.
    pub fn error(request_id: String, code: String, message: String) -> Self {
        let err = libgrite_core::GriteError::Ipc(format!("{}: {}", code, message));
        Self::from_report(request_id, &libgrite_core::ErrorReport::from(&err))
    }

    /// Create an error response carrying a command error exactly as the
    /// CLI would report it locally.
    pub fn from_report(request_id: String, report: &libgrite_core::ErrorReport) -> Self {
        Self {
            ipc_schema_version: IPC_SCHEMA_VERSION,
            request_id,
            ok: false,
            data: None,
            error: Some(IpcErrorPayload {
                code: report.code.clone(),
                message: report.message.clone(),
                details: None,
                suggestions: report.suggestions.clone(),
                exit_code: report.exit_code,
            }),
            warnings: Vec::new(),
        }
    }
}

/// Error payload in responses
#[derive(Archive, Serialize, Deserialize, Debug, Clone, SerdeSerialize, SerdeDeserialize)]
#[rkyv(derive(Debug))]
pub struct IpcErrorPayload {
    /// Error code (matches docs/cli-json.md)
    pub code: String,
    /// Human-readable error message
    pub message: String,
    /// Optional additional details (JSON-encoded)
    pub details: Option<String>,
    /// Actionable suggestions shown to the user
    pub suggestions: Vec<String>,
    /// Exit code the CLI must exit with
    pub exit_code: i32,
}

impl IpcErrorPayload {
    /// Convert back into the report the CLI renders
    pub fn to_report(&self) -> libgrite_core::ErrorReport {
        libgrite_core::ErrorReport {
            code: self.code.clone(),
            message: self.message.clone(),
            suggestions: self.suggestions.clone(),
            exit_code: self.exit_code,
        }
    }
}

/// Commands that can be sent to the daemon
///
/// These mirror the CLI commands. Payloads are equivalent to CLI flags.
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(derive(Debug))]
pub enum IpcCommand {
    // Issue commands
    IssueCreate {
        title: String,
        body: String,
        labels: Vec<String>,
    },
    IssueList {
        state: Option<String>,
        label: Option<String>,
        /// `created` (default) or `rank`
        sort: Option<String>,
    },
    IssueShow {
        issue_id: String,
    },
    IssueUpdate {
        issue_id: String,
        title: Option<String>,
        body: Option<String>,
        /// Acquire the issue lock for the duration of the command
        lock: bool,
    },
    IssueComment {
        issue_id: String,
        body: String,
        lock: bool,
    },
    /// Add (`remove = false`) or remove a label
    IssueLabel {
        issue_id: String,
        label: String,
        remove: bool,
        lock: bool,
    },
    /// Add (`remove = false`) or remove an assignee
    IssueAssign {
        issue_id: String,
        user: String,
        remove: bool,
        lock: bool,
    },
    IssueClose {
        issue_id: String,
        lock: bool,
    },
    IssueReopen {
        issue_id: String,
        lock: bool,
    },
    IssueLink {
        issue_id: String,
        url: String,
        note: Option<String>,
        lock: bool,
    },
    IssueAttach {
        issue_id: String,
        name: String,
        /// Hex-encoded SHA-256 of the attachment
        sha256: String,
        mime: String,
        lock: bool,
    },
    IssueDepAdd {
        issue_id: String,
        target_id: String,
        dep_type: String,
    },
    IssueDepRemove {
        issue_id: String,
        target_id: String,
        dep_type: String,
    },
    IssueDepList {
        issue_id: String,
        reverse: bool,
    },
    IssueDepTopo {
        state: Option<String>,
        label: Option<String>,
    },
    /// Move one issue: `position` is `top`, `bottom`, `before`, `after`
    /// or `clear`; `target` is set for `before` and `after`
    IssueRank {
        issue_id: String,
        position: String,
        target: Option<String>,
        lock: bool,
    },
    /// Apply an order (highest priority first) to a set of issues
    IssueRankOrder {
        issue_ids: Vec<String>,
    },
    /// Set (`Some`) or clear (`None`) an issue's score
    IssueScore {
        issue_id: String,
        score: Option<f64>,
        lock: bool,
    },

    // Database commands
    DbStats,

    // Export command
    Export {
        format: String,
        since: Option<String>,
    },

    // Rebuild command
    Rebuild {
        from_snapshot: bool,
    },

    // Sync command
    Sync {
        remote: String,
        pull: bool,
        push: bool,
    },

    // Snapshot commands
    SnapshotCreate,
    SnapshotList,
    SnapshotGc {
        keep: u32,
    },

    // Daemon commands
    DaemonStatus,
    DaemonStop,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_creation() {
        let req = IpcRequest::new(
            "test-123".to_string(),
            "/path/to/repo".to_string(),
            "abcd1234".to_string(),
            ".git/grite/actors/abcd1234".to_string(),
            IpcCommand::IssueList {
                state: Some("open".to_string()),
                label: None,
                sort: None,
            },
        );

        assert_eq!(req.ipc_schema_version, IPC_SCHEMA_VERSION);
        assert_eq!(req.request_id, "test-123");
    }

    #[test]
    fn test_response_success() {
        let resp = IpcResponse::success(
            "test-123".to_string(),
            Some(r#"{"issues": []}"#.to_string()),
        );

        assert!(resp.ok);
        assert!(resp.error.is_none());
        assert!(resp.data.is_some());
    }

    #[test]
    fn test_response_error() {
        // Daemon-level failures are reported as ipc_error (exit 6), keeping
        // the original code in the message.
        let resp = IpcResponse::error(
            "test-123".to_string(),
            "worker_unavailable".to_string(),
            "Worker channel closed".to_string(),
        );

        assert!(!resp.ok);
        assert!(resp.data.is_none());
        let err = resp.error.as_ref().unwrap();
        assert_eq!(err.code, "ipc_error");
        assert_eq!(err.exit_code, 6);
        assert!(err.message.contains("worker_unavailable"));
    }

    #[test]
    fn test_response_from_report_roundtrip() {
        let report = libgrite_core::ErrorReport::from(libgrite_core::GriteError::NotFound(
            "Issue abc not found".to_string(),
        ));
        let resp = IpcResponse::from_report("test-1".to_string(), &report);
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().to_report(), report);
        assert_eq!(report.code, "not_found");
        assert_eq!(report.exit_code, 3);

        // Survives the wire format.
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&resp).unwrap();
        let back: IpcResponse =
            rkyv::from_bytes::<IpcResponse, rkyv::rancor::Error>(&bytes).unwrap();
        assert_eq!(back.error.unwrap().to_report(), report);
    }

    #[test]
    fn test_rkyv_roundtrip() {
        let req = IpcRequest::new(
            "test-456".to_string(),
            "/repo".to_string(),
            "actor123".to_string(),
            ".git/grite/actors/actor123".to_string(),
            IpcCommand::IssueCreate {
                title: "Test Issue".to_string(),
                body: "Description".to_string(),
                labels: vec!["bug".to_string()],
            },
        );

        // Serialize
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&req).unwrap();

        // Deserialize
        let archived = rkyv::access::<ArchivedIpcRequest, rkyv::rancor::Error>(&bytes).unwrap();
        assert_eq!(archived.request_id, "test-456");
        assert_eq!(archived.ipc_schema_version, IPC_SCHEMA_VERSION);
    }
}

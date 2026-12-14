//! Daemon IPC tests for rank and score commands.
//!
//! Drives an in-process supervisor over a Unix socket, the same path the CLI
//! takes when it routes `grite issue rank|score|list` through the daemon.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use libgrite_ipc::framing::{read_framed, write_framed};
use libgrite_ipc::messages::IpcResponse;
use libgrite_ipc::{IpcCommand, IpcRequest};

/// Create a minimal git repo with grite actor initialized
fn setup_repo(dir: &Path) -> (String, String) {
    // Init git repo
    assert!(Command::new("git")
        .args(["init"])
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success());

    assert!(Command::new("git")
        .args(["config", "user.email", "test@test.com"])
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success());

    assert!(Command::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success());

    // Create actor directory structure
    let actor_id = "00112233445566778899aabbccddeeff";
    let actor_dir = dir.join(".git/grite/actors").join(actor_id);
    std::fs::create_dir_all(&actor_dir).unwrap();

    // Write actor config
    let config_content = format!("actor_id = \"{}\"\nlabel = \"test\"\n", actor_id);
    std::fs::write(actor_dir.join("config.toml"), config_content).unwrap();

    let repo_root = dir.to_string_lossy().to_string();
    let data_dir = actor_dir.to_string_lossy().to_string();
    (repo_root, data_dir)
}

/// Send a single IPC request over a Unix socket and return the response
fn send_request(
    socket_path: &str,
    repo_root: &str,
    actor_id: &str,
    data_dir: &str,
    request_id: &str,
    command: IpcCommand,
) -> Result<IpcResponse, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| format!("connect: {}", e))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let request = IpcRequest::new(
        request_id.to_string(),
        repo_root.to_string(),
        actor_id.to_string(),
        data_dir.to_string(),
        command,
    );

    let bytes =
        rkyv::to_bytes::<rkyv::rancor::Error>(&request).map_err(|e| format!("serialize: {}", e))?;

    write_framed(&mut stream, &bytes).map_err(|e| format!("write: {}", e))?;

    let response_bytes = read_framed(&mut stream).map_err(|e| format!("read: {}", e))?;

    let archived =
        rkyv::access::<rkyv::Archived<IpcResponse>, rkyv::rancor::Error>(&response_bytes)
            .map_err(|e| format!("access: {}", e))?;

    rkyv::deserialize::<IpcResponse, rkyv::rancor::Error>(archived)
        .map_err(|e| format!("deserialize: {}", e))
}

/// Start a supervisor and wait for the socket to appear
async fn start_supervisor(socket_path: String) -> tokio::task::JoinHandle<()> {
    use grite_daemon::supervisor::Supervisor;

    let sp = socket_path.clone();
    let handle = tokio::spawn(async move {
        let supervisor = Supervisor::new(sp, None);
        if let Err(e) = supervisor.run(std::future::pending::<()>()).await {
            eprintln!("Supervisor error: {}", e);
        }
    });

    // Wait for socket to appear
    let start = Instant::now();
    while !std::path::Path::new(&socket_path).exists() && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    handle
}

/// Stop the supervisor by sending DaemonStop
fn stop_supervisor(socket_path: &str, repo_root: &str, actor_id: &str, data_dir: &str) {
    let _ = send_request(
        socket_path,
        repo_root,
        actor_id,
        data_dir,
        "stop",
        IpcCommand::DaemonStop,
    );
}

const ACTOR: &str = "00112233445566778899aabbccddeeff";

struct Daemon {
    socket: String,
    repo_root: String,
    data_dir: String,
    counter: std::cell::Cell<u32>,
}

impl Daemon {
    /// Send a command; return the parsed `data` JSON, or the error payload
    fn call(&self, command: IpcCommand) -> Result<serde_json::Value, (String, String)> {
        let n = self.counter.get();
        self.counter.set(n + 1);
        let resp = send_request(
            &self.socket,
            &self.repo_root,
            ACTOR,
            &self.data_dir,
            &format!("req-{}", n),
            command,
        )
        .expect("transport");
        if resp.ok {
            Ok(serde_json::from_str(resp.data.as_deref().unwrap_or("null")).unwrap())
        } else {
            let e = resp.error.unwrap();
            Err((e.code, e.message))
        }
    }

    fn create(&self, title: &str) -> String {
        let data = self
            .call(IpcCommand::IssueCreate {
                title: title.to_string(),
                body: String::new(),
                labels: vec![],
            })
            .unwrap();
        data["issue_id"].as_str().unwrap().to_string()
    }

    fn backlog(&self) -> Vec<(String, serde_json::Value, serde_json::Value)> {
        let data = self
            .call(IpcCommand::IssueList {
                state: None,
                label: None,
                sort: Some("rank".to_string()),
            })
            .unwrap();
        assert_eq!(data["total"].as_u64().unwrap(), 3);
        data["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["issue_id"].as_str().unwrap().to_string(),
                    i["rank"].clone(),
                    i["score"].clone(),
                )
            })
            .collect()
    }

    fn order(&self) -> Vec<String> {
        self.backlog().into_iter().map(|(id, _, _)| id).collect()
    }

    fn rank(&self, issue: &str, position: &str, target: Option<&str>) -> serde_json::Value {
        self.call(IpcCommand::IssueRank {
            issue_id: issue.to_string(),
            position: position.to_string(),
            target: target.map(str::to_string),
            lock: false,
        })
        .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rank_score_and_sorted_list_via_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let (repo_root, data_dir) = setup_repo(temp.path());
    let socket = temp.path().join("d.sock").to_string_lossy().to_string();
    let supervisor = start_supervisor(socket.clone()).await;

    let d = Daemon {
        socket: socket.clone(),
        repo_root: repo_root.clone(),
        data_dir: data_dir.clone(),
        counter: std::cell::Cell::new(0),
    };
    let a = d.create("a");
    let b = d.create("b");
    let c = d.create("c");

    // Unranked: creation order, rank/score null
    let backlog = d.backlog();
    assert!(backlog.iter().all(|(_, r, s)| r.is_null() && s.is_null()));
    assert_eq!(d.order(), vec![a.clone(), b.clone(), c.clone()]);

    // Apply an order (prefix IDs accepted)
    let data = d
        .call(IpcCommand::IssueRankOrder {
            issue_ids: vec![c[..8].to_string(), a.clone()],
        })
        .unwrap();
    let moved: Vec<&str> = data["moved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["issue_id"].as_str().unwrap())
        .collect();
    assert_eq!(moved, vec![c.as_str(), a.as_str()]);
    assert_eq!(data["event_ids"].as_array().unwrap().len(), 2);
    assert!(data["wal_head"].is_string());
    assert_eq!(d.order(), vec![c.clone(), a.clone(), b.clone()]);

    // Single moves
    d.rank(&b, "top", None);
    assert_eq!(d.order(), vec![b.clone(), c.clone(), a.clone()]);
    d.rank(&a, "before", Some(&c));
    assert_eq!(d.order(), vec![b.clone(), a.clone(), c.clone()]);
    d.rank(&b, "after", Some(&c));
    assert_eq!(d.order(), vec![a.clone(), c.clone(), b.clone()]);
    let noop = d.rank(&b, "bottom", None);
    assert_eq!(noop["moved"], serde_json::json!([]));
    assert!(noop["wal_head"].is_null());
    let cleared = d.rank(&a, "clear", None);
    assert!(cleared["moved"][0]["rank"].is_null());
    assert_eq!(d.order(), vec![c.clone(), b.clone(), a.clone()]);

    // Score
    let data = d
        .call(IpcCommand::IssueScore {
            issue_id: c.clone(),
            score: Some(-0.25),
            lock: false,
        })
        .unwrap();
    assert_eq!(data["score"], -0.25);
    assert!(data["event_id"].is_string());
    let show = d
        .call(IpcCommand::IssueShow {
            issue_id: c.clone(),
        })
        .unwrap();
    assert_eq!(show["issue"]["score"], -0.25);
    assert!(show["issue"]["rank"].is_string());
    d.call(IpcCommand::IssueScore {
        issue_id: c.clone(),
        score: None,
        lock: false,
    })
    .unwrap();
    assert!(d.backlog()[0].2.is_null());

    // Errors come back as invalid_args, as in a local run
    let err = d
        .call(IpcCommand::IssueScore {
            issue_id: c.clone(),
            score: Some(f64::NAN),
            lock: false,
        })
        .unwrap_err();
    assert_eq!(err.0, "invalid_args");
    let err = d
        .call(IpcCommand::IssueRank {
            issue_id: c.clone(),
            position: "sideways".to_string(),
            target: None,
            lock: false,
        })
        .unwrap_err();
    assert_eq!(err.0, "invalid_args");
    let err = d
        .call(IpcCommand::IssueRankOrder {
            issue_ids: vec![a.clone(), a.clone()],
        })
        .unwrap_err();
    assert_eq!(err.0, "invalid_args");
    let err = d
        .call(IpcCommand::IssueList {
            state: None,
            label: None,
            sort: Some("priority".to_string()),
        })
        .unwrap_err();
    assert_eq!(err.0, "invalid_args");

    stop_supervisor(&socket, &repo_root, ACTOR, &data_dir);
    let _ = tokio::time::timeout(Duration::from_secs(5), supervisor).await;
}

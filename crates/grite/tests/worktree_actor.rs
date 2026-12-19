//! Linked worktrees of one clone get their own actor, so leases taken by an
//! agent in one worktree are seen as held by someone else in another.

mod common;

use common::{git, Repo};
use std::path::Path;
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    main: Repo,
    runtime: std::path::PathBuf,
    root: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    let runtime = root.join("run");
    let main = Repo::init(&root.join("main"), &runtime, None);
    git(
        &main.dir,
        &[
            "-c",
            "user.name=grite-test",
            "-c",
            "user.email=grite-test@invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    Fixture {
        _tmp: tmp,
        main,
        runtime,
        root,
    }
}

impl Fixture {
    fn add_worktree(&self, name: &str) -> Repo {
        let dir = self.root.join(name);
        git(
            &self.main.dir,
            &["worktree", "add", "-q", "-b", name, dir.to_str().unwrap()],
        );
        Repo {
            dir,
            runtime_dir: self.runtime.clone(),
            no_daemon: true,
        }
    }
}

fn current(repo: &Repo) -> (String, String) {
    let data = repo.ok(&["actor", "current"]);
    (
        data["actor_id"].as_str().unwrap().to_string(),
        data["source"].as_str().unwrap().to_string(),
    )
}

fn shared_default(main: &Path) -> String {
    std::fs::read_to_string(main.join(".git/grite/config.toml")).unwrap()
}

#[test]
fn each_linked_worktree_gets_its_own_actor() {
    let f = fixture();
    let (main_actor, source) = current(&f.main);
    assert_eq!(source, "repo_default");
    let shared_before = shared_default(&f.main.dir);

    let wt = f.add_worktree("wt-a");
    let (wt_actor, source) = current(&wt);
    assert_ne!(wt_actor, main_actor, "worktree shares the main actor");
    assert_eq!(source, "auto", "the first command mints the actor");

    // Later commands in the worktree reuse it; the main checkout keeps its own.
    assert_eq!(current(&wt), (wt_actor.clone(), "worktree_default".into()));
    assert_eq!(
        current(&f.main),
        (main_actor.clone(), "repo_default".into())
    );
    assert_eq!(shared_default(&f.main.dir), shared_before);

    // A second worktree is a third identity.
    let wt_b = f.add_worktree("wt-b");
    let (wt_b_actor, _) = current(&wt_b);
    assert_ne!(wt_b_actor, main_actor);
    assert_ne!(wt_b_actor, wt_actor);

    // Writes are attributed to the worktree's actor.
    let id = wt.create_issue("from the worktree", &[]);
    let shown = f.main.ok(&["issue", "show", &id]);
    let text = shown.to_string();
    assert!(
        text.contains(&wt_actor),
        "issue not attributed to the worktree actor: {shown}"
    );
}

#[test]
fn leases_conflict_across_worktrees() {
    let f = fixture();
    let wt = f.add_worktree("wt-a");

    f.main.ok(&["lock", "acquire", "issue:shared-task"]);
    let out = wt.run(&["--json", "lock", "acquire", "issue:shared-task"]);
    assert!(
        !out.status.success(),
        "a second worktree took a lease the main checkout holds: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("held by"), "{text}");
}

#[test]
fn init_and_actor_use_in_a_worktree_stay_in_that_worktree() {
    let f = fixture();
    let (main_actor, _) = current(&f.main);
    let shared_before = shared_default(&f.main.dir);

    let wt = f.add_worktree("wt-a");
    let init = wt.ok(&["init", "--no-agents-md"]);
    assert_eq!(init["action"], "created");
    let wt_actor = init["actor_id"].as_str().unwrap().to_string();
    assert_ne!(wt_actor, main_actor);
    assert!(
        init["repo_config"].as_str().unwrap().contains("worktrees"),
        "{init}"
    );
    // Running init again finds the worktree's actor.
    let again = wt.ok(&["init", "--no-agents-md"]);
    assert_eq!(again["action"], "existing");
    assert_eq!(again["actor_id"], wt_actor.as_str());
    assert_eq!(current(&wt), (wt_actor.clone(), "worktree_default".into()));

    // `actor use` in the worktree changes only the worktree's default.
    wt.ok(&["actor", "use", &main_actor]);
    assert_eq!(current(&wt).0, main_actor);
    assert_eq!(shared_default(&f.main.dir), shared_before);
    assert_eq!(current(&f.main), (main_actor, "repo_default".into()));
}

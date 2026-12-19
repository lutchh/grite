use std::path::{Path, PathBuf};

use crate::cli::Cli;
use git2::Repository;
use libgrite_core::{
    config::{
        actor_dir, list_actors, load_actor_config, load_repo_config, repo_sled_path,
        save_actor_config, save_repo_config, RepoConfig,
    },
    types::actor::ActorConfig,
    types::ids::{generate_actor_id, id_to_hex},
    GriteError, GriteStore, LockedStore,
};
use libgrite_git::{GitError, WalManager};
use libgrite_ipc::{DaemonLock, IpcClient};

/// Source of actor selection
#[derive(Debug, Clone, Copy)]
pub enum ActorSource {
    DataDir,
    Flag,
    RepoDefault,
    /// The linked worktree's own default actor
    WorktreeDefault,
    Auto,
}

impl ActorSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActorSource::DataDir => "env",
            ActorSource::Flag => "flag",
            ActorSource::RepoDefault => "repo_default",
            ActorSource::WorktreeDefault => "worktree_default",
            ActorSource::Auto => "auto",
        }
    }
}

/// Execution mode for commands
pub enum ExecutionMode {
    /// Execute locally (no daemon or daemon skipped)
    Local,
    /// Route through daemon via IPC
    Daemon { client: IpcClient, endpoint: String },
    /// Daemon lock is valid but IPC unreachable
    Blocked { lock: DaemonLock },
}

impl std::fmt::Debug for ExecutionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecutionMode::Local => write!(f, "Local"),
            ExecutionMode::Daemon { endpoint, .. } => {
                write!(f, "Daemon {{ endpoint: {} }}", endpoint)
            }
            ExecutionMode::Blocked { lock } => {
                write!(
                    f,
                    "Blocked {{ pid: {}, expires_in: {}ms }}",
                    lock.pid,
                    lock.time_remaining_ms()
                )
            }
        }
    }
}

/// Resolved context for a grite command
pub struct GriteContext {
    pub git_dir: PathBuf,
    pub actor_id: String,
    pub data_dir: PathBuf,
    pub source: ActorSource,
}

impl GriteContext {
    /// Find the shared git directory (commondir) for this repository.
    ///
    /// Works in both regular repositories and git worktrees.
    /// For worktrees, returns the main repository's .git directory
    /// where refs/grite/* and .git/grite/ data are stored.
    ///
    /// Uses git2::Repository::discover() which handles:
    /// - Walking up directories to find .git
    /// - Reading .git files (gitlinks) in worktrees
    pub fn find_git_dir() -> Result<PathBuf, GriteError> {
        Self::find_git_dir_at(std::env::current_dir()?)
    }

    pub fn find_git_dir_at(path: impl AsRef<Path>) -> Result<PathBuf, GriteError> {
        let repo = Repository::discover(path.as_ref()).map_err(|_| {
            GriteError::NotFound("Not a git repository (or any parent)".to_string())
        })?;

        // commondir() returns:
        // - For normal repos: the .git directory
        // - For worktrees: the main repo's .git directory (shared)
        Ok(repo.commondir().to_path_buf())
    }

    /// The private git directory of the linked worktree containing `path`
    /// (`.git/worktrees/<name>`), or `None` in the main checkout.
    ///
    /// Each linked worktree keeps its own default actor in
    /// `<worktree git dir>/grite/config.toml`, so agents working in separate
    /// worktrees of one clone get separate identities and separate leases.
    pub fn find_worktree_git_dir_at(path: impl AsRef<Path>) -> Result<Option<PathBuf>, GriteError> {
        let repo = Repository::discover(path.as_ref()).map_err(|_| {
            GriteError::NotFound("Not a git repository (or any parent)".to_string())
        })?;
        if repo.path() == repo.commondir() {
            return Ok(None);
        }
        Ok(Some(repo.path().to_path_buf()))
    }

    /// [`Self::find_worktree_git_dir_at`] for the current directory.
    pub fn find_worktree_git_dir() -> Result<Option<PathBuf>, GriteError> {
        Self::find_worktree_git_dir_at(std::env::current_dir()?)
    }

    /// Check if we're currently in a git worktree (not the main repo).
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn is_worktree() -> Result<bool, GriteError> {
        Self::is_worktree_at(std::env::current_dir()?)
    }

    #[cfg(test)]
    pub fn is_worktree_at(path: impl AsRef<Path>) -> Result<bool, GriteError> {
        let repo = Repository::discover(path.as_ref()).map_err(|_| {
            GriteError::NotFound("Not a git repository (or any parent)".to_string())
        })?;

        // In a worktree, path() != commondir()
        Ok(repo.path() != repo.commondir())
    }

    /// Resolve the actor context from CLI options
    /// Resolution order from cli.md:
    /// 1. --data-dir or GRITE_HOME
    /// 2. --actor <id>
    /// 3. Repo default in .git/grite/config.toml
    /// 4. Auto-init a new actor if none exists
    pub fn resolve(cli: &Cli) -> Result<Self, GriteError> {
        let git_dir = Self::find_git_dir()?;

        // 1. Check --data-dir or GRITE_HOME
        if let Some(ref data_dir) = cli.data_dir {
            let config = load_actor_config(data_dir)?;
            return Ok(Self {
                git_dir,
                actor_id: config.actor_id.clone(),
                data_dir: data_dir.clone(),
                source: ActorSource::DataDir,
            });
        }

        if let Ok(grit_home) = std::env::var("GRITE_HOME") {
            let data_dir = PathBuf::from(grit_home);
            let config = load_actor_config(&data_dir)?;
            return Ok(Self {
                git_dir,
                actor_id: config.actor_id.clone(),
                data_dir,
                source: ActorSource::DataDir,
            });
        }

        // 2. Check --actor flag
        if let Some(ref actor_id) = cli.actor {
            let data_dir = actor_dir(&git_dir, actor_id);
            let config = load_actor_config(&data_dir)?;
            return Ok(Self {
                git_dir,
                actor_id: config.actor_id.clone(),
                data_dir,
                source: ActorSource::Flag,
            });
        }

        // 3. In a linked worktree, the worktree's own default actor. A
        //    worktree without one gets a new actor here, rather than sharing
        //    the main checkout's identity (and its leases).
        if let Some(worktree_dir) = Self::find_worktree_git_dir()? {
            if let Some(default_actor) =
                load_repo_config(&worktree_dir)?.and_then(|c| c.default_actor)
            {
                let data_dir = actor_dir(&git_dir, &default_actor);
                if let Ok(config) = load_actor_config(&data_dir) {
                    return Ok(Self {
                        git_dir,
                        actor_id: config.actor_id.clone(),
                        data_dir,
                        source: ActorSource::WorktreeDefault,
                    });
                }
            }
            let (actor_id, data_dir, _) = create_actor(&git_dir)?;
            save_repo_config(
                &worktree_dir,
                &RepoConfig {
                    default_actor: Some(actor_id.clone()),
                    ..Default::default()
                },
            )?;
            return Ok(Self {
                git_dir,
                actor_id,
                data_dir,
                source: ActorSource::Auto,
            });
        }

        // 4. Check repo default
        if let Some(repo_config) = load_repo_config(&git_dir)? {
            if let Some(ref default_actor) = repo_config.default_actor {
                let data_dir = actor_dir(&git_dir, default_actor);
                if let Ok(config) = load_actor_config(&data_dir) {
                    return Ok(Self {
                        git_dir,
                        actor_id: config.actor_id.clone(),
                        data_dir,
                        source: ActorSource::RepoDefault,
                    });
                }
            }
        }

        // 5. Check if any actors exist
        let actors = list_actors(&git_dir)?;
        if let Some(first_actor) = actors.first() {
            let data_dir = actor_dir(&git_dir, &first_actor.actor_id);
            return Ok(Self {
                git_dir,
                actor_id: first_actor.actor_id.clone(),
                data_dir,
                source: ActorSource::Auto,
            });
        }

        // No actors exist - auto-init
        let actor_id = generate_actor_id();
        let actor_id_hex = id_to_hex(&actor_id);
        let data_dir = actor_dir(&git_dir, &actor_id_hex);
        let config = ActorConfig::new(actor_id, None);

        // Create actor directory and config
        save_actor_config(&data_dir, &config)?;

        // Set as repo default
        let repo_config = RepoConfig {
            default_actor: Some(actor_id_hex.clone()),
            ..Default::default()
        };
        save_repo_config(&git_dir, &repo_config)?;

        Ok(Self {
            git_dir,
            actor_id: actor_id_hex,
            data_dir,
            source: ActorSource::Auto,
        })
    }

    /// Open the store for this context with exclusive filesystem lock.
    ///
    /// Returns `GriteError::DbBusy` if another process holds the lock.
    pub fn open_store(&self) -> Result<LockedStore, GriteError> {
        GriteStore::open_locked(&repo_sled_path(&self.git_dir))
    }

    /// Get the sled database path
    pub fn sled_path(&self) -> PathBuf {
        repo_sled_path(&self.git_dir)
    }

    /// Open the WAL manager
    pub fn open_wal(&self) -> Result<WalManager, GitError> {
        WalManager::open(&self.git_dir)
    }

    /// Get the repository root path
    pub fn repo_root(&self) -> PathBuf {
        self.git_dir.parent().unwrap_or(&self.git_dir).to_path_buf()
    }

    /// Determine execution mode (local vs daemon)
    ///
    /// Resolution order:
    /// 1. If --no-daemon flag is set, always use Local
    /// 2. Check for daemon.lock file in data directory
    /// 3. If lock exists and is valid, try to connect to daemon
    /// 4. If connection succeeds, return Daemon mode
    /// 5. If lock is valid but connection fails, return Blocked
    /// 6. If no lock or lock is expired, return Local
    pub fn execution_mode(&self, no_daemon: bool) -> ExecutionMode {
        // 1. Check --no-daemon flag
        if no_daemon {
            return ExecutionMode::Local;
        }

        // 2. Check for daemon lock
        match DaemonLock::read(&self.git_dir.join("grite")) {
            Ok(Some(lock)) => {
                // 3. Check if lock is still valid
                if lock.is_expired() {
                    // Lock expired, can execute locally
                    return ExecutionMode::Local;
                }

                // 4. Try to connect to daemon
                match IpcClient::connect(&lock.ipc_endpoint) {
                    Ok(client) => ExecutionMode::Daemon {
                        endpoint: lock.ipc_endpoint.clone(),
                        client,
                    },
                    Err(_) => {
                        // 5. Lock valid but can't connect - blocked
                        ExecutionMode::Blocked { lock }
                    }
                }
            }
            Ok(None) => {
                // No lock file, execute locally
                ExecutionMode::Local
            }
            Err(_) => {
                // Error reading lock, execute locally
                ExecutionMode::Local
            }
        }
    }
}

/// Create a new actor under the shared grite directory and return its hex id,
/// data directory and config.
fn create_actor(git_dir: &Path) -> Result<(String, PathBuf, ActorConfig), GriteError> {
    let actor_id = generate_actor_id();
    let actor_id_hex = id_to_hex(&actor_id);
    let data_dir = actor_dir(git_dir, &actor_id_hex);
    let config = ActorConfig::new(actor_id, None);
    save_actor_config(&data_dir, &config)?;
    Ok((actor_id_hex, data_dir, config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    /// Helper to run git commands
    fn git(args: &[&str], dir: &std::path::Path) -> bool {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn test_find_git_dir_normal_repo() {
        let temp = TempDir::new().unwrap();
        assert!(git(&["init"], temp.path()));

        let git_dir = GriteContext::find_git_dir_at(temp.path()).unwrap();
        assert_eq!(
            git_dir.canonicalize().unwrap(),
            temp.path().join(".git").canonicalize().unwrap()
        );
    }

    #[test]
    fn test_find_git_dir_worktree() {
        use git2::Repository;

        let temp = TempDir::new().unwrap();
        let main_repo = temp.path().join("main");
        let worktree_path = temp.path().join("feature");
        std::fs::create_dir_all(&main_repo).unwrap();

        // Create main repo with initial commit
        assert!(git(&["init"], &main_repo));
        assert!(git(&["config", "user.email", "test@test.com"], &main_repo));
        assert!(git(&["config", "user.name", "Test"], &main_repo));
        assert!(git(&["commit", "--allow-empty", "-m", "init"], &main_repo));

        // Create worktree
        assert!(git(
            &[
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "-b",
                "feature"
            ],
            &main_repo
        ));

        // Verify .git is a file in worktree (not a directory)
        let git_file = worktree_path.join(".git");
        assert!(
            git_file.is_file(),
            ".git should be a file in worktree, not a directory"
        );

        // Use git2 directly to test the worktree discovery logic
        let repo =
            Repository::discover(&worktree_path).expect("Should discover repo from worktree");

        // commondir should be the main repo's .git
        let commondir = repo.commondir();
        let expected_commondir = main_repo.join(".git").canonicalize().unwrap();
        let actual_commondir = commondir.canonicalize().unwrap();
        assert_eq!(actual_commondir, expected_commondir);

        // path() should be different from commondir() for worktrees
        assert_ne!(
            repo.path(),
            repo.commondir(),
            "In worktree, path() != commondir()"
        );
    }

    #[test]
    fn test_is_worktree_main_repo() {
        let temp = TempDir::new().unwrap();
        assert!(git(&["init"], temp.path()));

        // Main repo is not a worktree
        assert!(!GriteContext::is_worktree_at(temp.path()).unwrap());
    }

    #[test]
    fn test_find_git_dir_subdirectory() {
        let temp = TempDir::new().unwrap();
        assert!(git(&["init"], temp.path()));

        // Create subdirectory
        let subdir = temp.path().join("src").join("deep");
        std::fs::create_dir_all(&subdir).unwrap();

        // Should still find .git from parent
        let git_dir = GriteContext::find_git_dir_at(&subdir).unwrap();
        assert_eq!(
            git_dir.canonicalize().unwrap(),
            temp.path().join(".git").canonicalize().unwrap()
        );
    }
}

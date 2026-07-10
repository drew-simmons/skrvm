use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub kind: String,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub project_slug: String,
    pub assignee: Option<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
    /// Opt-in worker gate: when non-empty, an issue must carry at least one of
    /// these labels to be eligible for dispatch. Critical for large/shared
    /// trackers so the bot never claims human-owned tickets.
    pub required_labels: Vec<String>,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        // Zero-config default: the credential-free local demo tracker so a
        // freshly launched app is immediately dispatch-valid with no setup.
        Self {
            kind: "local".to_string(),
            endpoint: String::new(),
            api_key: None,
            project_slug: "DEMO".to_string(),
            assignee: None,
            active_states: vec!["Todo".to_string(), "In Progress".to_string()],
            terminal_states: vec![
                "Closed".to_string(),
                "Cancelled".to_string(),
                "Canceled".to_string(),
                "Duplicate".to_string(),
                "Done".to_string(),
            ],
            required_labels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PollingConfig {
    pub interval_ms: u64,
}

impl Default for PollingConfig {
    fn default() -> Self {
        Self { interval_ms: 30000 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub root: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        let mut tmp = env::temp_dir();
        tmp.push("skrvm_workspaces");
        Self {
            root: tmp.to_string_lossy().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub max_concurrent_agents: usize,
    pub max_turns: usize,
    pub max_retry_backoff_ms: u64,
    pub max_concurrent_agents_by_state: HashMap<String, usize>,
    /// Team-size profile that drives wizard defaults ("solo", "small", "large").
    /// Purely informational on the backend; recorded for round-tripping.
    pub team_profile: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_concurrent_agents: 10,
            max_turns: 20,
            max_retry_backoff_ms: 300000,
            max_concurrent_agents_by_state: HashMap::new(),
            team_profile: "small".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexConfig {
    pub command: String,
    pub protocol: String,
    pub approval_policy: serde_json::Value,
    pub thread_sandbox: String,
    pub turn_sandbox_policy: Option<serde_json::Value>,
    pub turn_timeout_ms: u64,
    pub read_timeout_ms: u64,
    pub stall_timeout_ms: u64,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            command: "codex app-server".to_string(),
            protocol: "jsonrpc".to_string(),
            approval_policy: serde_json::json!({
                "reject": {
                    "sandbox_approval": true,
                    "rules": true,
                    "mcp_elicitations": true
                }
            }),
            thread_sandbox: "workspace-write".to_string(),
            turn_sandbox_policy: None,
            turn_timeout_ms: 3600000,
            read_timeout_ms: 5000,
            stall_timeout_ms: 300000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub after_create: Option<String>,
    pub before_run: Option<String>,
    pub after_run: Option<String>,
    pub timeout_ms: u64,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            after_create: None,
            before_run: None,
            after_run: None,
            timeout_ms: 60000,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub tracker: TrackerConfig,
    pub polling: PollingConfig,
    pub workspace: WorkspaceConfig,
    pub agent: AgentConfig,
    #[serde(
        rename = "agents",
        alias = "codex",
        alias = "kiro",
        alias = "antigravity",
        alias = "agy"
    )]
    pub codex: CodexConfig,
    pub hooks: HooksConfig,
    #[serde(skip)]
    pub project_dir: Option<String>,
}

impl Settings {
    /// Finalizes settings by resolving environment references (e.g. `$LINEAR_API_KEY`) and expanding paths
    pub fn finalize(&mut self, workflow_dir: &Path) {
        self.project_dir = Some(workflow_dir.to_string_lossy().to_string());
        // Never substitute credentials from another provider. An explicit
        // `$VAR` that is missing stays missing so validation reports it.
        self.tracker.api_key = match self.tracker.api_key.as_deref() {
            Some(api_key) => resolve_env_ref(api_key),
            None => tracker_api_key_from_env(&self.tracker.kind),
        };

        self.tracker.assignee = match self.tracker.assignee.as_deref() {
            Some(assignee) => resolve_env_ref(assignee),
            None => tracker_assignee_from_env(&self.tracker.kind),
        };

        // Normalize the opt-in worker label gate (drop blank entries)
        self.tracker
            .required_labels
            .retain(|l| !l.trim().is_empty());

        if self.tracker.kind == "github" && self.tracker.endpoint.is_empty() {
            self.tracker.endpoint = "https://api.github.com".to_string();
        }

        if self.tracker.kind == "gitlab" && self.tracker.endpoint.is_empty() {
            self.tracker.endpoint = "https://gitlab.com".to_string();
        }

        if (self.tracker.kind == "local" || self.tracker.kind == "memory")
            && !self.tracker.endpoint.is_empty()
        {
            let local_path = expand_path(&self.tracker.endpoint);
            self.tracker.endpoint = if local_path.is_relative() {
                workflow_dir.join(local_path)
            } else {
                local_path
            }
            .to_string_lossy()
            .to_string();
        }

        // Workspace Path resolution
        let raw_root =
            resolve_env_ref(&self.workspace.root).unwrap_or_else(|| self.workspace.root.clone());
        let expanded = expand_path(&raw_root);

        let absolute_path = if expanded.is_relative() {
            workflow_dir.join(expanded)
        } else {
            expanded
        };
        self.workspace.root = absolute_path.to_string_lossy().to_string();

        // If the command starts with a relative path (e.g. "./scratch/mock_agent.sh"),
        // resolve it relative to workflow_dir or workflow_dir's parent directory
        // so it can execute successfully inside sandboxed workspaces.
        if self.codex.command.starts_with("./") || self.codex.command.starts_with("../") {
            let parts: Vec<&str> = self.codex.command.splitn(2, ' ').collect();
            let exec_path = PathBuf::from(parts[0]);

            let mut resolved_path = None;
            let path_in_workflow_dir = workflow_dir.join(&exec_path);
            if path_in_workflow_dir.exists() {
                resolved_path = Some(path_in_workflow_dir);
            } else if let Some(parent) = workflow_dir.parent() {
                let path_in_parent = parent.join(&exec_path);
                if path_in_parent.exists() {
                    resolved_path = Some(path_in_parent);
                }
            }

            if let Some(abs_exec) = resolved_path {
                let abs_exec_str = abs_exec.to_string_lossy().to_string();
                if parts.len() > 1 {
                    self.codex.command = format!("{} {}", abs_exec_str, parts[1]);
                } else {
                    self.codex.command = abs_exec_str;
                }
            }
        }
    }

    /// Performs preflight validation
    pub fn validate(&self) -> Result<(), String> {
        if self.tracker.kind.is_empty() {
            return Err("tracker.kind is missing".to_string());
        }

        if self.tracker.kind != "linear"
            && self.tracker.kind != "jira"
            && self.tracker.kind != "local"
            && self.tracker.kind != "memory"
            && self.tracker.kind != "github"
            && self.tracker.kind != "gitlab"
        {
            return Err(format!("Unsupported tracker kind: {}", self.tracker.kind));
        }

        if self.tracker.kind == "linear" {
            if self.tracker.api_key.is_none() || self.tracker.api_key.as_ref().unwrap().is_empty() {
                return Err(
                    "Missing Linear API token. Export LINEAR_API_KEY or set tracker.api_key"
                        .to_string(),
                );
            }
            if self.tracker.project_slug.is_empty() {
                return Err("Missing Linear project_slug".to_string());
            }
        }

        if self.tracker.kind == "jira" {
            if self.tracker.api_key.is_none() || self.tracker.api_key.as_ref().unwrap().is_empty() {
                return Err(
                    "Missing Jira API token. Export JIRA_API_KEY or set tracker.api_key"
                        .to_string(),
                );
            }
            if self.tracker.project_slug.is_empty() {
                return Err("Missing Jira project_slug".to_string());
            }
            if self.tracker.endpoint.is_empty() {
                return Err("Missing Jira endpoint".to_string());
            }
        }

        if self.tracker.kind == "github" {
            if self.tracker.api_key.is_none() || self.tracker.api_key.as_ref().unwrap().is_empty() {
                return Err(
                    "Missing GitHub API token. Export GITHUB_TOKEN or set tracker.api_key"
                        .to_string(),
                );
            }
            if self.tracker.project_slug.is_empty() {
                return Err("Missing GitHub project_slug".to_string());
            }
        }

        if self.tracker.kind == "gitlab" {
            if self.tracker.api_key.is_none() || self.tracker.api_key.as_ref().unwrap().is_empty() {
                return Err(
                    "Missing GitLab API token. Export GITLAB_TOKEN or set tracker.api_key"
                        .to_string(),
                );
            }
            if self.tracker.project_slug.is_empty() {
                return Err("Missing GitLab project_slug".to_string());
            }
        }

        if self.codex.command.is_empty() {
            return Err("codex.command is empty".to_string());
        }

        if self.codex.protocol != "jsonrpc"
            && self.codex.protocol != "oneshot"
            && self.codex.protocol != "oneshot-arg"
        {
            return Err(format!(
                "Unsupported agent protocol: {}. Must be 'jsonrpc', 'oneshot', or 'oneshot-arg'",
                self.codex.protocol
            ));
        }

        if self.polling.interval_ms == 0 {
            return Err("polling.interval_ms must be greater than zero".to_string());
        }

        if self.agent.max_concurrent_agents == 0 {
            return Err("agent.max_concurrent_agents must be greater than zero".to_string());
        }

        if self.agent.max_turns == 0 {
            return Err("agent.max_turns must be greater than zero".to_string());
        }

        if self.codex.turn_timeout_ms == 0 {
            return Err("agents.turn_timeout_ms must be greater than zero".to_string());
        }

        Ok(())
    }
}

fn tracker_api_key_from_env(kind: &str) -> Option<String> {
    let names: &[&str] = match kind {
        "linear" => &["LINEAR_API_KEY"],
        "jira" => &["JIRA_API_KEY", "JIRA_API_TOKEN"],
        "github" => &["GITHUB_TOKEN", "GITHUB_API_KEY"],
        "gitlab" => &["GITLAB_TOKEN", "GITLAB_API_KEY", "GITLAB_API_TOKEN"],
        _ => &[],
    };
    names.iter().find_map(|name| env::var(name).ok())
}

fn tracker_assignee_from_env(kind: &str) -> Option<String> {
    let name = match kind {
        "linear" => "LINEAR_ASSIGNEE",
        "jira" => "JIRA_ASSIGNEE",
        "github" => "GITHUB_ASSIGNEE",
        "gitlab" => "GITLAB_ASSIGNEE",
        _ => return None,
    };
    env::var(name).ok()
}

/// Resolves environment variable references like `$VAR`
fn resolve_env_ref(val: &str) -> Option<String> {
    if let Some(env_name) = val.strip_prefix('$') {
        env::var(env_name).ok()
    } else {
        Some(val.to_string())
    }
}

/// Expands `~` home directory to absolute path
fn expand_path(val: &str) -> PathBuf {
    if let Some(suffix) = val.strip_prefix('~') {
        if let Some(home) = dirs::home_dir() {
            let tail = if suffix.starts_with('/') || suffix.starts_with('\\') {
                &suffix[1..]
            } else {
                suffix
            };
            home.join(tail)
        } else {
            PathBuf::from(val)
        }
    } else {
        PathBuf::from(val)
    }
}

use crate::agent_runner::{self, AgentUpdate, TokenDelta};
use crate::config::Settings;
use crate::path_safety;
use crate::tracker::{self, Issue};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use tauri::Emitter;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone, serde::Serialize)]
pub struct RunningEntry {
    pub pid: Option<u32>,
    pub identifier: String,
    pub issue: Issue,
    pub workspace_path: Option<String>,
    pub session_id: Option<String>,
    pub last_event: Option<String>,
    pub last_message: Option<String>,
    pub last_event_at: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub turn_count: usize,
    pub retry_attempt: usize,
    pub started_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RetryEntry {
    pub issue_id: String,
    pub identifier: String,
    pub attempt: usize,
    pub due_at_ms: u64, // Monotonic time in ms
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BlockedEntry {
    pub issue_id: String,
    pub identifier: String,
    pub issue: Issue,
    pub session_id: Option<String>,
    pub error: String,
    pub blocked_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CodexTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OrchestratorState {
    pub poll_interval_ms: u64,
    pub max_concurrent_agents: usize,
    pub running: HashMap<String, RunningEntry>,
    pub completed: HashSet<String>,
    pub claimed: HashSet<String>,
    pub blocked: HashMap<String, BlockedEntry>,
    pub retry_attempts: HashMap<String, RetryEntry>,
    pub backlog: Vec<Issue>,
    pub codex_totals: CodexTotals,
    pub last_error: Option<String>,
}

pub struct Orchestrator {
    pub state: Arc<RwLock<OrchestratorState>>,
    pub workflow_store: Arc<RwLock<crate::workflow::WorkflowStore>>,
    worker_stops: Arc<Mutex<HashMap<String, watch::Sender<Option<agent_runner::StopReason>>>>>,
    operator_instructions: Arc<Mutex<HashMap<String, String>>>,
}

impl Orchestrator {
    pub fn new(workflow_store: crate::workflow::WorkflowStore) -> Self {
        let initial_config = workflow_store
            .get_current()
            .map(|w| w.config)
            .unwrap_or_default();

        let state = Arc::new(RwLock::new(OrchestratorState {
            poll_interval_ms: initial_config.polling.interval_ms,
            max_concurrent_agents: initial_config.agent.max_concurrent_agents,
            running: HashMap::new(),
            completed: HashSet::new(),
            claimed: HashSet::new(),
            blocked: HashMap::new(),
            retry_attempts: HashMap::new(),
            backlog: Vec::new(),
            codex_totals: CodexTotals {
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
            },
            last_error: None,
        }));

        Self {
            state,
            workflow_store: Arc::new(RwLock::new(workflow_store)),
            worker_stops: Arc::new(Mutex::new(HashMap::new())),
            operator_instructions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn unblock_issue(&self, issue_id: &str, instruction: Option<String>) -> Result<(), String> {
        let mut state = self
            .state
            .write()
            .map_err(|e| format!("Failed to write state lock: {}", e))?;
        if state.blocked.remove(issue_id).is_none() {
            return Err("Issue is not currently in a blocked state".to_string());
        }
        state.claimed.remove(issue_id);
        drop(state);

        if let Some(instruction) = instruction.filter(|value| !value.trim().is_empty()) {
            self.operator_instructions
                .lock()
                .map_err(|e| format!("Failed to store operator guidance: {}", e))?
                .insert(issue_id.to_string(), instruction);
        }
        Ok(())
    }

    fn request_stop(&self, issue_id: &str, reason: agent_runner::StopReason) {
        if let Ok(stops) = self.worker_stops.lock() {
            if let Some(sender) = stops.get(issue_id) {
                sender.send(Some(reason)).ok();
            }
        }
    }

    /// Ticks the orchestrator poll cycle
    pub async fn tick(&self, app_handle: &tauri::AppHandle) -> Result<(), String> {
        // 1. Dynamic reload of WORKFLOW.md
        let settings = {
            let mut store = self.workflow_store.write().map_err(|e| e.to_string())?;
            match store.poll_and_reload() {
                Ok(Some(workflow)) => {
                    let mut state = self.state.write().map_err(|e| e.to_string())?;
                    state.poll_interval_ms = workflow.config.polling.interval_ms;
                    state.max_concurrent_agents = workflow.config.agent.max_concurrent_agents;
                    state.last_error = None;
                    workflow.config
                }
                Ok(None) => store.get_current().map(|w| w.config).unwrap_or_default(),
                Err(e) => {
                    let mut state = self.state.write().map_err(|e| e.to_string())?;
                    state.last_error = Some(format!("Reload error: {}", e));
                    store.get_current().map(|w| w.config).unwrap_or_default()
                }
            }
        };

        // 2. Perform active-running reconciliation and cleanup
        self.reconcile_running(&settings).await?;
        self.reconcile_blocked(&settings).await?;

        // 3. Process due retries
        self.process_retries(&settings, app_handle).await?;

        // 4. Fetch candidate issues and dispatch new workers
        let candidates = match tracker::fetch_candidate_issues(&settings).await {
            Ok(candidates) => {
                let mut state = self.state.write().map_err(|e| e.to_string())?;
                state.backlog = candidates.clone();
                candidates
            }
            Err(e) => {
                let mut state = self.state.write().map_err(|e| e.to_string())?;
                state.last_error = Some(format!("Failed to fetch tracker candidates: {}", e));
                Vec::new()
            }
        };

        let available_slots = {
            let state = self.state.read().map_err(|e| e.to_string())?;
            let running_count = state.running.len();
            state.max_concurrent_agents.saturating_sub(running_count)
        };

        if available_slots > 0 && !candidates.is_empty() {
            let mut sorted = candidates;
            // Sort priority: (1..4 preferred, others/null sort last), oldest first
            sorted.sort_by(|a, b| {
                let rank_a = priority_rank(a.priority);
                let rank_b = priority_rank(b.priority);
                if rank_a != rank_b {
                    rank_a.cmp(&rank_b)
                } else {
                    a.created_at.cmp(&b.created_at)
                }
            });

            for issue in sorted {
                if self.should_dispatch(&issue, &settings)? {
                    self.dispatch_issue(issue, &settings, 0, app_handle).await?;
                    if self.state.read().map_err(|e| e.to_string())?.running.len()
                        >= settings.agent.max_concurrent_agents
                    {
                        break;
                    }
                }
            }
        }

        // Notify dashboard client of the state refresh
        app_handle.emit("orchestrator-state-updated", ()).ok();

        Ok(())
    }

    /// Determines if an issue is eligible to be dispatched
    fn should_dispatch(&self, issue: &Issue, settings: &Settings) -> Result<bool, String> {
        let state = self.state.read().map_err(|e| e.to_string())?;

        // Basic exclusions
        if state.claimed.contains(&issue.id)
            || state.running.contains_key(&issue.id)
            || state.blocked.contains_key(&issue.id)
            || state.completed.contains(&issue.id)
        {
            return Ok(false);
        }

        if !issue_is_tracker_eligible(issue, settings) {
            return Ok(false);
        }

        // State-level concurrency limit checks
        let count_in_state = state
            .running
            .values()
            .filter(|r| r.issue.state.to_lowercase() == issue.state.to_lowercase())
            .count();
        let limit_for_state = settings
            .agent
            .max_concurrent_agents_by_state
            .get(&issue.state.to_lowercase())
            .copied()
            .unwrap_or(settings.agent.max_concurrent_agents);

        if count_in_state >= limit_for_state {
            return Ok(false);
        }

        Ok(true)
    }

    /// Dispatches worker for a single issue in a separate tokio task
    async fn dispatch_issue(
        &self,
        issue: Issue,
        settings: &Settings,
        attempt: usize,
        app_handle: &tauri::AppHandle,
    ) -> Result<(), String> {
        let issue_id = issue.id.clone();
        let identifier = issue.identifier.clone();

        // 1. Prepare workspace
        let workspace_root = Path::new(&settings.workspace.root);
        let sanitized_key = path_safety::get_workspace_dir_name(&issue.identifier, &issue.title);
        let workspace_path = workspace_root.join(sanitized_key);
        let workspace_is_new = !workspace_path.exists();
        let absolute_workspace =
            path_safety::validate_workspace_cwd(&workspace_path, workspace_root)?;

        if workspace_is_new {
            // Execute hooks.after_create
            if let Some(ref hook) = settings.hooks.after_create {
                println!(
                    "[Orchestrator] Running after_create hook for workspace {:?}",
                    absolute_workspace
                );
                if let Err(e) = agent_runner::run_issue_hook(
                    hook,
                    &absolute_workspace,
                    settings,
                    &issue,
                    attempt,
                )
                .await
                {
                    cleanup_workspace(&absolute_workspace, workspace_root);
                    return Err(format!("after_create hook failed: {}", e));
                }
            }
        }

        // 2. Claim issue and register its running entry
        {
            let mut state = self.state.write().map_err(|e| e.to_string())?;
            state.claimed.insert(issue_id.clone());
            state.completed.remove(&issue_id);
            state.running.insert(
                issue_id.clone(),
                RunningEntry {
                    pid: None,
                    identifier: identifier.clone(),
                    issue: issue.clone(),
                    workspace_path: Some(absolute_workspace.to_string_lossy().to_string()),
                    session_id: None,
                    last_event: None,
                    last_message: None,
                    last_event_at: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    turn_count: 0,
                    retry_attempt: attempt,
                    started_at: chrono::Utc::now().to_rfc3339(),
                },
            );
        }

        // 3. Spawn tokio task
        let state_arc = self.state.clone();
        let settings_clone = settings.clone();
        let app_handle_clone = app_handle.clone();
        let (tx, mut rx) = mpsc::channel::<AgentUpdate>(100);
        let (stop_tx, stop_rx) = watch::channel(None);
        self.worker_stops
            .lock()
            .map_err(|e| format!("Failed to register worker stop channel: {}", e))?
            .insert(issue_id.clone(), stop_tx);
        let operator_instruction = self
            .operator_instructions
            .lock()
            .map_err(|e| format!("Failed to read operator guidance: {}", e))?
            .remove(&issue_id);
        let prompt_template = self
            .workflow_store
            .read()
            .unwrap()
            .get_current()
            .map(|w| w.prompt_template)
            .unwrap_or_default();
        let worker_stops = self.worker_stops.clone();

        tauri::async_runtime::spawn(async move {
            let runner_task = tokio::spawn(agent_runner::run_agent(
                agent_runner::AgentRunRequest {
                    issue: issue.clone(),
                    workspace: absolute_workspace.clone(),
                    settings: settings_clone.clone(),
                    prompt_template,
                    attempt,
                    operator_instruction,
                },
                stop_rx,
                tx,
            ));

            // Wait for all updates to drain
            let mut final_session_id = None;
            let mut final_tokens = TokenDelta {
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
            };

            let history_dir = absolute_workspace.join("history");
            std::fs::create_dir_all(&history_dir).ok();
            let history_file = history_dir.join(format!("{}-attempt-{}.jsonl", issue_id, attempt));

            // Write header line if file doesn't exist
            if !history_file.exists() {
                let header = serde_json::json!({
                    "type": "header",
                    "issue_id": issue_id.clone(),
                    "identifier": identifier.clone(),
                    "title": issue.title.clone(),
                    "attempt": attempt,
                    "started_at": chrono::Utc::now().to_rfc3339(),
                });
                if let Ok(json_str) = serde_json::to_string(&header) {
                    std::fs::write(&history_file, format!("{}\n", json_str)).ok();
                }
            }

            while let Some(update) = rx.recv().await {
                // Write update to history file
                let line = serde_json::json!({
                    "type": "update",
                    "data": update
                });
                if let Ok(json_str) = serde_json::to_string(&line) {
                    if let Ok(mut file) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&history_file)
                    {
                        use std::io::Write;
                        writeln!(file, "{}", json_str).ok();
                    }
                }

                // Update live entry
                if let Ok(mut state) = state_arc.write() {
                    if let Some(entry) = state.running.get_mut(&issue_id) {
                        if update.pid.is_some() {
                            entry.pid = update.pid;
                        }
                        if update.session_id.is_some() {
                            entry.session_id = update.session_id.clone();
                            final_session_id = update.session_id.clone();
                        }
                        if update.turn_count > 0 {
                            entry.turn_count = update.turn_count;
                        }
                        entry.last_event = Some(update.event.clone());
                        entry.last_message = update.message.clone();
                        entry.last_event_at = Some(update.timestamp.clone());

                        if let Some(ref delta) = update.token_delta {
                            entry.input_tokens = delta.input_tokens;
                            entry.output_tokens = delta.output_tokens;
                            entry.total_tokens = delta.total_tokens;
                            final_tokens = delta.clone();
                        }
                    }
                }
                // Emit update to frontend
                app_handle_clone.emit("agent-update", update).ok();
            }

            let runner_res = match runner_task.await {
                Ok(result) => result,
                Err(error) => Err(format!("Agent runner task failed: {}", error)),
            };
            if let Ok(mut stops) = worker_stops.lock() {
                stops.remove(&issue_id);
            }

            // Remove from running maps
            let was_blocked = matches!(runner_res, Err(ref e) if e == "turn_input_required");
            let stopped_terminal = matches!(
                runner_res,
                Err(ref e) if e == agent_runner::StopReason::Terminal.error_code()
            );
            let stopped_ineligible = matches!(
                runner_res,
                Err(ref e) if e == agent_runner::StopReason::Ineligible.error_code()
            );

            let mut state = state_arc.write().unwrap();
            state.running.remove(&issue_id);

            // Record aggregate token usage totals
            state.codex_totals.input_tokens += final_tokens.input_tokens;
            state.codex_totals.output_tokens += final_tokens.output_tokens;
            state.codex_totals.total_tokens += final_tokens.total_tokens;

            if stopped_terminal {
                state.claimed.remove(&issue_id);
                state.completed.insert(issue_id.clone());
            } else if stopped_ineligible {
                state.claimed.remove(&issue_id);
            } else if was_blocked {
                // Relocate to blocked map
                state.blocked.insert(
                    issue_id.clone(),
                    BlockedEntry {
                        issue_id: issue_id.clone(),
                        identifier: identifier.clone(),
                        issue: issue.clone(),
                        session_id: final_session_id,
                        error: "Operator manual input required".to_string(),
                        blocked_at: chrono::Utc::now().to_rfc3339(),
                    },
                );
                println!(
                    "[Orchestrator] Issue {} has been blocked waiting for user input",
                    identifier
                );
            } else {
                // Release claim & schedule retry or continuation
                state.claimed.remove(&issue_id);

                match runner_res {
                    Ok(_) => {
                        println!(
                            "[Orchestrator] Worker for {} exited successfully.",
                            identifier
                        );
                        let next_attempt = attempt + 1;
                        if should_schedule_success_continuation(&settings_clone)
                            && next_attempt < settings_clone.agent.max_turns
                        {
                            // Successful continuation tick (1000ms delay to re-fetch candidate state)
                            println!("[Orchestrator] Scheduling continuation for {}.", identifier);

                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as u64;

                            state.retry_attempts.insert(
                                issue_id.clone(),
                                RetryEntry {
                                    issue_id: issue_id.clone(),
                                    identifier: identifier.clone(),
                                    attempt: next_attempt,
                                    due_at_ms: now_ms + 1000,
                                    error: None,
                                },
                            );
                        } else {
                            state.completed.insert(issue_id.clone());
                        }
                    }
                    Err(e) => {
                        // Exponential backoff retry scheduling
                        let next_attempt = attempt + 1;
                        if next_attempt >= settings_clone.agent.max_turns {
                            state.claimed.insert(issue_id.clone());
                            state.blocked.insert(
                                issue_id.clone(),
                                BlockedEntry {
                                    issue_id: issue_id.clone(),
                                    identifier: identifier.clone(),
                                    issue: issue.clone(),
                                    session_id: final_session_id,
                                    error: format!(
                                        "Stopped after {} failed agent runs. Last error: {}",
                                        settings_clone.agent.max_turns, e
                                    ),
                                    blocked_at: chrono::Utc::now().to_rfc3339(),
                                },
                            );
                            app_handle_clone.emit("orchestrator-state-updated", ()).ok();
                            return;
                        }
                        let exponent = next_attempt.saturating_sub(1).min(20) as u32;
                        let delay = std::cmp::min(
                            10_000u64.saturating_mul(1u64 << exponent),
                            settings_clone.agent.max_retry_backoff_ms,
                        );

                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as u64;

                        println!(
                            "[Orchestrator] Worker for {} failed ({}). Retrying in {}ms (Attempt {}).",
                            identifier, e, delay, next_attempt
                        );

                        state.completed.remove(&issue_id);
                        state.retry_attempts.insert(
                            issue_id.clone(),
                            RetryEntry {
                                issue_id: issue_id.clone(),
                                identifier: identifier.clone(),
                                attempt: next_attempt,
                                due_at_ms: now_ms + delay,
                                error: Some(e),
                            },
                        );
                    }
                }
            }

            drop(state);
            if stopped_terminal && absolute_workspace.exists() {
                cleanup_workspace(
                    &absolute_workspace,
                    Path::new(&settings_clone.workspace.root),
                );
            }

            app_handle_clone.emit("orchestrator-state-updated", ()).ok();
        });

        Ok(())
    }

    /// Process retry timers that are due
    async fn process_retries(
        &self,
        settings: &Settings,
        app_handle: &tauri::AppHandle,
    ) -> Result<(), String> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let due_ids: Vec<String> = {
            let state = self.state.read().map_err(|e| e.to_string())?;
            state
                .retry_attempts
                .iter()
                .filter(|(_, retry)| now_ms >= retry.due_at_ms)
                .map(|(id, _)| id.clone())
                .collect()
        };

        if !due_ids.is_empty() {
            match tracker::fetch_issue_states_by_ids(settings, &due_ids).await {
                Ok(refreshed_issues) => {
                    let terminal_set: HashSet<String> = settings
                        .tracker
                        .terminal_states
                        .iter()
                        .map(|s| s.to_lowercase())
                        .collect();
                    let mut refreshed_by_id: HashMap<String, Issue> = refreshed_issues
                        .into_iter()
                        .map(|issue| (issue.id.clone(), issue))
                        .collect();

                    for issue_id in due_ids {
                        let Some(mut retry) = ({
                            let mut state = self.state.write().map_err(|e| e.to_string())?;
                            state.retry_attempts.remove(&issue_id)
                        }) else {
                            continue;
                        };

                        let Some(issue) = refreshed_by_id.remove(&issue_id) else {
                            let mut state = self.state.write().map_err(|e| e.to_string())?;
                            state.claimed.remove(&issue_id);
                            state.completed.remove(&issue_id);
                            continue;
                        };

                        if terminal_set.contains(&issue.state.to_lowercase()) {
                            // Workspace terminal cleanup
                            {
                                let mut state = self.state.write().map_err(|e| e.to_string())?;
                                state.completed.insert(issue.id.clone());
                                state.claimed.remove(&issue.id);
                            }

                            let workspace_root = Path::new(&settings.workspace.root);
                            let sanitized_key = path_safety::get_workspace_dir_name(
                                &issue.identifier,
                                &issue.title,
                            );
                            let workspace_path = workspace_root.join(sanitized_key);
                            if workspace_path.exists() {
                                cleanup_workspace(&workspace_path, workspace_root);
                            }
                        } else if !issue_is_tracker_eligible(&issue, settings) {
                            let mut state = self.state.write().map_err(|e| e.to_string())?;
                            state.claimed.remove(&issue.id);
                            state.completed.remove(&issue.id);
                        } else {
                            // Re-dispatch
                            if let Err(error) = self
                                .dispatch_issue(issue, settings, retry.attempt, app_handle)
                                .await
                            {
                                retry.due_at_ms = now_ms.saturating_add(10_000);
                                retry.error = Some(error.clone());
                                let mut state = self.state.write().map_err(|e| e.to_string())?;
                                state.retry_attempts.insert(issue_id, retry);
                                state.last_error =
                                    Some(format!("Failed to restart retry worker: {}", error));
                            }
                        }
                    }
                }
                Err(e) => {
                    let mut state = self.state.write().map_err(|e| e.to_string())?;
                    state.last_error = Some(format!("Retry state refresh failed: {}", e));
                }
            }
        }

        Ok(())
    }

    /// Refreshes states for running workers to terminate cancelled or finished tasks
    async fn reconcile_running(&self, settings: &Settings) -> Result<(), String> {
        let running_ids: Vec<String> = {
            let state = self.state.read().map_err(|e| e.to_string())?;
            state.running.keys().cloned().collect()
        };

        if running_ids.is_empty() {
            return Ok(());
        }

        match tracker::fetch_issue_states_by_ids(settings, &running_ids).await {
            Ok(refreshed) => {
                let refreshed_ids: HashSet<String> =
                    refreshed.iter().map(|issue| issue.id.clone()).collect();
                let terminal_set: HashSet<String> = settings
                    .tracker
                    .terminal_states
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect();
                let active_set: HashSet<String> = settings
                    .tracker
                    .active_states
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect();

                let mut state = self.state.write().map_err(|e| e.to_string())?;

                for issue in refreshed {
                    if terminal_set.contains(&issue.state.to_lowercase()) {
                        // Signal the runner so it can terminate its child process before cleanup.
                        println!(
                            "[Reconciler] Terminating issue {} due to terminal state",
                            issue.identifier
                        );
                        if let Some(entry) = state.running.get_mut(&issue.id) {
                            entry.last_event = Some("stopping".to_string());
                            entry.last_message =
                                Some("Tracker issue reached a terminal state".to_string());
                        }
                        self.request_stop(&issue.id, agent_runner::StopReason::Terminal);
                    } else if !active_set.contains(&issue.state.to_lowercase())
                        || !issue.assigned_to_worker
                    {
                        println!(
                            "[Reconciler] Terminating issue {} due to state transition",
                            issue.identifier
                        );
                        if let Some(entry) = state.running.get_mut(&issue.id) {
                            entry.last_event = Some("stopping".to_string());
                            entry.last_message =
                                Some("Tracker issue is no longer eligible".to_string());
                        }
                        self.request_stop(&issue.id, agent_runner::StopReason::Ineligible);
                    } else {
                        // Keep operating, refresh cached issue snapshot
                        if let Some(entry) = state.running.get_mut(&issue.id) {
                            entry.issue = issue;
                        }
                    }
                }

                for missing_id in running_ids.iter().filter(|id| !refreshed_ids.contains(*id)) {
                    if let Some(entry) = state.running.get_mut(missing_id) {
                        entry.last_event = Some("stopping".to_string());
                        entry.last_message = Some("Tracker issue no longer exists".to_string());
                    }
                    self.request_stop(missing_id, agent_runner::StopReason::Ineligible);
                }
            }
            Err(e) => {
                let mut state = self.state.write().map_err(|e| e.to_string())?;
                state.last_error = Some(format!("Running issue state refresh failed: {}", e));
            }
        }

        Ok(())
    }

    /// Refreshes states for blocked issues
    async fn reconcile_blocked(&self, settings: &Settings) -> Result<(), String> {
        let blocked_ids: Vec<String> = {
            let state = self.state.read().map_err(|e| e.to_string())?;
            state.blocked.keys().cloned().collect()
        };

        if blocked_ids.is_empty() {
            return Ok(());
        }

        match tracker::fetch_issue_states_by_ids(settings, &blocked_ids).await {
            Ok(refreshed) => {
                let refreshed_ids: HashSet<String> =
                    refreshed.iter().map(|issue| issue.id.clone()).collect();
                let terminal_set: HashSet<String> = settings
                    .tracker
                    .terminal_states
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect();
                let active_set: HashSet<String> = settings
                    .tracker
                    .active_states
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect();

                let mut state = self.state.write().map_err(|e| e.to_string())?;

                for issue in refreshed {
                    if terminal_set.contains(&issue.state.to_lowercase()) {
                        println!(
                            "[Reconciler] Releasing blocked issue {} due to terminal state",
                            issue.identifier
                        );
                        state.blocked.remove(&issue.id);
                        state.claimed.remove(&issue.id);

                        let workspace_root = Path::new(&settings.workspace.root);
                        let sanitized_key =
                            path_safety::get_workspace_dir_name(&issue.identifier, &issue.title);
                        let workspace_path = workspace_root.join(sanitized_key);
                        if workspace_path.exists() {
                            cleanup_workspace(&workspace_path, workspace_root);
                        }
                    } else if !active_set.contains(&issue.state.to_lowercase())
                        || !issue.assigned_to_worker
                    {
                        println!(
                            "[Reconciler] Releasing blocked issue {} due to state transition",
                            issue.identifier
                        );
                        state.blocked.remove(&issue.id);
                        state.claimed.remove(&issue.id);
                    } else {
                        if let Some(entry) = state.blocked.get_mut(&issue.id) {
                            entry.issue = issue;
                        }
                    }
                }

                for missing_id in blocked_ids.iter().filter(|id| !refreshed_ids.contains(*id)) {
                    state.blocked.remove(missing_id);
                    state.claimed.remove(missing_id);
                }
            }
            Err(e) => {
                let mut state = self.state.write().map_err(|e| e.to_string())?;
                state.last_error = Some(format!("Blocked issue state refresh failed: {}", e));
            }
        }

        Ok(())
    }

    /// Triggers terminal workspace cleanups at startup
    pub async fn run_startup_cleanup(&self) {
        let settings = {
            let store = self.workflow_store.read().unwrap();
            store.get_current().map(|w| w.config).unwrap_or_default()
        };

        if (settings.tracker.kind == "local" || settings.tracker.kind == "memory")
            && settings.tracker.endpoint.is_empty()
        {
            return;
        }

        println!("[Cleanup] Running startup terminal workspace cleanup...");
        match tracker::fetch_issues_by_states(&settings, &settings.tracker.terminal_states).await {
            Ok(terminal_issues) => {
                let workspace_root = Path::new(&settings.workspace.root);
                for issue in terminal_issues {
                    let sanitized =
                        path_safety::get_workspace_dir_name(&issue.identifier, &issue.title);
                    let path = workspace_root.join(sanitized);
                    if path.exists() {
                        println!("[Cleanup] Removing terminal workspace at {:?}", path);
                        cleanup_workspace(&path, workspace_root);
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "[Cleanup] Warning: Failed to fetch terminal issues during startup: {}",
                    e
                );
            }
        }
    }
}

pub fn get_archive_dir() -> PathBuf {
    if let Some(mut home) = dirs::home_dir() {
        home.push(".skrvm");
        home.push("archive");
        home
    } else {
        std::env::temp_dir().join("skrvm_archive")
    }
}

fn cleanup_workspace(workspace_path: &Path, workspace_root: &Path) {
    match path_safety::validate_workspace_cwd(workspace_path, workspace_root) {
        Ok(validated_path) => {
            archive_history_before_deletion(&validated_path);
            if let Err(error) = std::fs::remove_dir_all(&validated_path) {
                eprintln!(
                    "[Orchestrator] Failed to remove workspace {:?}: {}",
                    validated_path, error
                );
            }
        }
        Err(error) => eprintln!(
            "[Orchestrator] Refusing to clean up unsafe workspace {:?}: {}",
            workspace_path, error
        ),
    }
}

pub fn archive_history_before_deletion(workspace_path: &Path) {
    let history_dir = workspace_path.join("history");
    if history_dir.exists() {
        let archive_dir = get_archive_dir();
        if let Err(e) = std::fs::create_dir_all(&archive_dir) {
            eprintln!("[Orchestrator] Failed to create archive directory: {}", e);
            return;
        }

        if let Ok(entries) = std::fs::read_dir(&history_dir) {
            for entry in entries.flatten() {
                let file_path = entry.path();
                if file_path.is_file() && file_path.extension().is_some_and(|ext| ext == "jsonl") {
                    if let Some(file_name) = file_path.file_name() {
                        let dest_path = archive_dir.join(file_name);
                        if let Err(e) = std::fs::copy(&file_path, &dest_path) {
                            eprintln!(
                                "[Orchestrator] Failed to copy history file {:?}: {}",
                                file_name, e
                            );
                        } else {
                            println!("[Orchestrator] Archived history file {:?}", file_name);
                        }
                    }
                }
            }
        }
    }
}

/// Normalizes priority field mapping (1..4 standard)
fn should_schedule_success_continuation(settings: &Settings) -> bool {
    settings.codex.protocol == "jsonrpc"
}

fn issue_is_tracker_eligible(issue: &Issue, settings: &Settings) -> bool {
    if !issue.assigned_to_worker
        || !issue_passes_label_gate(issue, &settings.tracker.required_labels)
    {
        return false;
    }

    let active_states: HashSet<String> = settings
        .tracker
        .active_states
        .iter()
        .map(|state| state.to_lowercase())
        .collect();
    if !active_states.contains(&issue.state.to_lowercase()) {
        return false;
    }

    if issue.state.eq_ignore_ascii_case("todo") {
        let terminal_states: HashSet<String> = settings
            .tracker
            .terminal_states
            .iter()
            .map(|state| state.to_lowercase())
            .collect();
        if issue.blocked_by.iter().any(|blocker| {
            blocker
                .state
                .as_ref()
                .is_some_and(|state| !terminal_states.contains(&state.to_lowercase()))
        }) {
            return false;
        }
    }

    true
}

/// Returns true when the issue satisfies the opt-in label gate. An empty gate
/// (no required labels configured) accepts every issue, preserving the simple
/// solo/small-team experience. Matching is case-insensitive.
fn issue_passes_label_gate(issue: &Issue, required_labels: &[String]) -> bool {
    if required_labels.is_empty() {
        return true;
    }
    let issue_labels: HashSet<String> = issue.labels.iter().map(|l| l.to_lowercase()).collect();
    required_labels
        .iter()
        .any(|l| issue_labels.contains(&l.to_lowercase()))
}

fn priority_rank(priority: Option<i64>) -> i64 {
    match priority {
        Some(p) if (1..=4).contains(&p) => p,
        _ => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::BlockerRef;
    use crate::workflow::WorkflowStore;

    fn make_test_orchestrator() -> Orchestrator {
        let store = WorkflowStore::new(std::path::PathBuf::from("dummy_workflow.md"));
        Orchestrator::new(store)
    }

    #[test]
    fn test_success_continuation_disabled_for_oneshot() {
        let mut settings = Settings::default();
        settings.codex.protocol = "oneshot".to_string();

        assert!(!should_schedule_success_continuation(&settings));
    }

    #[test]
    fn test_success_continuation_enabled_for_jsonrpc() {
        let mut settings = Settings::default();
        settings.codex.protocol = "jsonrpc".to_string();

        assert!(should_schedule_success_continuation(&settings));
    }

    #[test]
    fn test_should_dispatch_basic_eligibility() {
        let orch = make_test_orchestrator();
        let settings = Settings::default();

        let issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Test ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // Standard Todo issue assigned to worker should be eligible
        assert!(orch.should_dispatch(&issue, &settings).unwrap());

        // Issue not assigned to worker should NOT be eligible
        let mut unassigned = issue.clone();
        unassigned.assigned_to_worker = false;
        assert!(!orch.should_dispatch(&unassigned, &settings).unwrap());
    }

    #[test]
    fn test_should_dispatch_exclusions() {
        let orch = make_test_orchestrator();
        let settings = Settings::default();

        let issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Test ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // Claimed issue should NOT be eligible
        {
            let mut state = orch.state.write().unwrap();
            state.claimed.insert("issue-1".to_string());
        }
        assert!(!orch.should_dispatch(&issue, &settings).unwrap());

        // Completed issue should NOT be eligible
        {
            let mut state = orch.state.write().unwrap();
            state.claimed.clear();
            state.completed.insert("issue-1".to_string());
        }
        assert!(!orch.should_dispatch(&issue, &settings).unwrap());
    }

    #[test]
    fn test_should_dispatch_upstream_blocker() {
        let orch = make_test_orchestrator();
        let settings = Settings::default();

        // Issue blocked by a non-terminal blocker state should NOT be eligible
        let blocked_issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Blocked ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![BlockerRef {
                id: "issue-2".to_string(),
                identifier: "PROJ-2".to_string(),
                state: Some("In Progress".to_string()),
            }],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        assert!(!orch.should_dispatch(&blocked_issue, &settings).unwrap());

        // Issue blocked by a terminal blocker state (e.g. Done) SHOULD be eligible
        let cleared_issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Blocked ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![BlockerRef {
                id: "issue-2".to_string(),
                identifier: "PROJ-2".to_string(),
                state: Some("Done".to_string()),
            }],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        assert!(orch.should_dispatch(&cleared_issue, &settings).unwrap());
    }

    #[test]
    fn test_issue_passes_label_gate() {
        let mut issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Labeled ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec!["Bug".to_string(), "skrvm".to_string()],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // Empty gate accepts everything (solo/small-team default)
        assert!(issue_passes_label_gate(&issue, &[]));

        // Matching label (case-insensitive) passes
        assert!(issue_passes_label_gate(&issue, &["SKRVM".to_string()]));

        // No matching label is rejected
        assert!(!issue_passes_label_gate(&issue, &["automate".to_string()]));

        // Any-of semantics: one of several required labels is enough
        assert!(issue_passes_label_gate(
            &issue,
            &["automate".to_string(), "bug".to_string()]
        ));

        // An unlabeled issue cannot pass a non-empty gate
        issue.labels.clear();
        assert!(!issue_passes_label_gate(&issue, &["skrvm".to_string()]));
    }

    #[test]
    fn test_should_dispatch_respects_label_gate() {
        let orch = make_test_orchestrator();
        let mut settings = Settings::default();
        settings.tracker.required_labels = vec!["skrvm".to_string()];

        let mut issue = Issue {
            id: "issue-1".to_string(),
            identifier: "PROJ-1".to_string(),
            title: "Gated ticket".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec!["enhancement".to_string()],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // Missing the required label: not eligible
        assert!(!orch.should_dispatch(&issue, &settings).unwrap());

        // Carrying the required label: eligible
        issue.labels.push("skrvm".to_string());
        assert!(orch.should_dispatch(&issue, &settings).unwrap());
    }

    #[test]
    fn test_archive_history_before_deletion() {
        let temp_dir = std::env::temp_dir().join(format!(
            "skrvm_test_workspace_{}",
            chrono::Utc::now().timestamp_millis()
        ));
        let history_dir = temp_dir.join("history");
        std::fs::create_dir_all(&history_dir).unwrap();

        let file_path = history_dir.join("test-session.jsonl");
        std::fs::write(&file_path, "mock-data\n").unwrap();

        archive_history_before_deletion(&temp_dir);

        let archive_dir = get_archive_dir();
        let archived_file = archive_dir.join("test-session.jsonl");

        assert!(archived_file.exists());

        // Clean up
        std::fs::remove_dir_all(&temp_dir).ok();
        std::fs::remove_file(&archived_file).ok();
    }

    #[test]
    fn test_metrics_jsonrpc_success() {
        let orch = make_test_orchestrator();
        let issue_id = "test-issue-jsonrpc".to_string();
        let identifier = "PROJ-101".to_string();

        let issue = Issue {
            id: issue_id.clone(),
            identifier: identifier.clone(),
            title: "Test ticket JSON-RPC".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // 1. Simulate claiming and starting execution
        {
            let mut state = orch.state.write().unwrap();
            state.claimed.insert(issue_id.clone());
            state.running.insert(
                issue_id.clone(),
                RunningEntry {
                    pid: Some(12345),
                    identifier: identifier.clone(),
                    issue: issue.clone(),
                    workspace_path: None,
                    session_id: Some("session-jsonrpc".to_string()),
                    last_event: None,
                    last_message: None,
                    last_event_at: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    turn_count: 0,
                    retry_attempt: 0,
                    started_at: chrono::Utc::now().to_rfc3339(),
                },
            );
        }

        // Verify metrics at start
        {
            let state = orch.state.read().unwrap();
            assert_eq!(state.running.len(), 1); // ACTIVE WORKERS = 1
            assert_eq!(state.claimed.len(), 1); // CLAIMS IN QUEUE = 1
            assert_eq!(state.blocked.len(), 0); // BLOCKED HANDOFFS = 0
            assert_eq!(state.codex_totals.total_tokens, 0); // TOTAL TOKENS CONSUMED = 0
        }

        // 2. Simulate streaming turn completions and updating token counts
        let mock_delta = crate::agent_runner::TokenDelta {
            input_tokens: 150,
            output_tokens: 50,
            total_tokens: 200,
        };

        {
            let mut state = orch.state.write().unwrap();
            if let Some(entry) = state.running.get_mut(&issue_id) {
                entry.input_tokens = mock_delta.input_tokens;
                entry.output_tokens = mock_delta.output_tokens;
                entry.total_tokens = mock_delta.total_tokens;
                entry.turn_count = 1;
            }
        }

        // 3. Simulate completion (runner exits Ok)
        {
            let mut state = orch.state.write().unwrap();
            state.running.remove(&issue_id);
            state.claimed.remove(&issue_id);
            state.completed.insert(issue_id.clone());

            // Accumulate tokens (equivalent to dispatch_issue completion block)
            state.codex_totals.input_tokens += mock_delta.input_tokens;
            state.codex_totals.output_tokens += mock_delta.output_tokens;
            state.codex_totals.total_tokens += mock_delta.total_tokens;
        }

        // Verify metrics at complete
        {
            let state = orch.state.read().unwrap();
            assert_eq!(state.running.len(), 0); // ACTIVE WORKERS = 0
            assert_eq!(state.claimed.len(), 0); // CLAIMS IN QUEUE = 0
            assert_eq!(state.blocked.len(), 0); // BLOCKED HANDOFFS = 0
            assert_eq!(state.codex_totals.total_tokens, 200); // TOTAL TOKENS CONSUMED = 200
            assert!(state.completed.contains(&issue_id));
        }
    }

    #[test]
    fn test_metrics_oneshot_success() {
        let orch = make_test_orchestrator();
        let issue_id = "test-issue-oneshot".to_string();
        let identifier = "PROJ-102".to_string();

        let issue = Issue {
            id: issue_id.clone(),
            identifier: identifier.clone(),
            title: "Test ticket One-shot".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // 1. Simulate claiming and starting execution
        {
            let mut state = orch.state.write().unwrap();
            state.claimed.insert(issue_id.clone());
            state.running.insert(
                issue_id.clone(),
                RunningEntry {
                    pid: Some(12346),
                    identifier: identifier.clone(),
                    issue: issue.clone(),
                    workspace_path: None,
                    session_id: Some("session-oneshot".to_string()),
                    last_event: None,
                    last_message: None,
                    last_event_at: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    turn_count: 1,
                    retry_attempt: 0,
                    started_at: chrono::Utc::now().to_rfc3339(),
                },
            );
        }

        // Verify metrics at start
        {
            let state = orch.state.read().unwrap();
            assert_eq!(state.running.len(), 1); // ACTIVE WORKERS = 1
            assert_eq!(state.claimed.len(), 1); // CLAIMS IN QUEUE = 1
            assert_eq!(state.codex_totals.total_tokens, 0); // TOTAL TOKENS CONSUMED = 0
        }

        // 2. Simulate completion (runner exits Ok - oneshot does not send token updates)
        {
            let mut state = orch.state.write().unwrap();
            state.running.remove(&issue_id);
            state.claimed.remove(&issue_id);
            state.completed.insert(issue_id.clone());
        }

        // Verify metrics at complete
        {
            let state = orch.state.read().unwrap();
            assert_eq!(state.running.len(), 0); // ACTIVE WORKERS = 0
            assert_eq!(state.claimed.len(), 0); // CLAIMS IN QUEUE = 0
            assert_eq!(state.codex_totals.total_tokens, 0); // TOTAL TOKENS CONSUMED = 0
            assert!(state.completed.contains(&issue_id));
        }
    }

    #[test]
    fn test_metrics_blocked_handoff() {
        let orch = make_test_orchestrator();
        let issue_id = "test-issue-blocked".to_string();
        let identifier = "PROJ-103".to_string();

        let issue = Issue {
            id: issue_id.clone(),
            identifier: identifier.clone(),
            title: "Test ticket Blocked".to_string(),
            description: None,
            priority: None,
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        };

        // 1. Simulate claiming and starting execution
        {
            let mut state = orch.state.write().unwrap();
            state.claimed.insert(issue_id.clone());
            state.running.insert(
                issue_id.clone(),
                RunningEntry {
                    pid: Some(12347),
                    identifier: identifier.clone(),
                    issue: issue.clone(),
                    workspace_path: None,
                    session_id: Some("session-blocked".to_string()),
                    last_event: None,
                    last_message: None,
                    last_event_at: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    turn_count: 1,
                    retry_attempt: 0,
                    started_at: chrono::Utc::now().to_rfc3339(),
                },
            );
        }

        // 2. Simulate runner blocking on manual operator input (was_blocked is true)
        {
            let mut state = orch.state.write().unwrap();
            state.running.remove(&issue_id);

            // Relocate to blocked map
            state.blocked.insert(
                issue_id.clone(),
                BlockedEntry {
                    issue_id: issue_id.clone(),
                    identifier: identifier.clone(),
                    issue: issue.clone(),
                    session_id: Some("session-blocked".to_string()),
                    error: "Operator manual input required".to_string(),
                    blocked_at: chrono::Utc::now().to_rfc3339(),
                },
            );
        }

        // Verify metrics at blocked state
        {
            let state = orch.state.read().unwrap();
            assert_eq!(state.running.len(), 0); // ACTIVE WORKERS = 0 (worker exits/pauses)
            assert_eq!(state.claimed.len(), 1); // CLAIMS IN QUEUE = 1 (remains locked/claimed)
            assert_eq!(state.blocked.len(), 1); // BLOCKED HANDOFFS = 1 (indicates action required)
        }
    }
}

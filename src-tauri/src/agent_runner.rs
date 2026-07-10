use crate::config::Settings;
use crate::tracker::Issue;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

/// Represents an event emitted by the agent runner during execution
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentUpdate {
    pub issue_id: String,
    pub event: String,
    pub timestamp: String,
    pub pid: Option<u32>,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub turn_count: usize,
    pub message: Option<String>,
    pub token_delta: Option<TokenDelta>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TokenDelta {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

pub struct AgentRunRequest {
    pub issue: Issue,
    pub workspace: PathBuf,
    pub settings: Settings,
    pub prompt_template: String,
    pub attempt: usize,
    pub operator_instruction: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Ineligible,
    Terminal,
}

impl StopReason {
    pub fn error_code(self) -> &'static str {
        match self {
            Self::Ineligible => "agent_stopped_ineligible",
            Self::Terminal => "agent_stopped_terminal",
        }
    }
}

fn forward_output<R>(
    reader: R,
    stream: &'static str,
    issue_id: String,
    tx: mpsc::Sender<AgentUpdate>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message = if line.chars().count() > 4000 {
                format!(
                    "[{}] {}…",
                    stream,
                    line.chars().take(4000).collect::<String>()
                )
            } else {
                format!("[{}] {}", stream, line)
            };
            tx.send(AgentUpdate {
                issue_id: issue_id.clone(),
                event: "agent_output".to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                pid: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                turn_count: 0,
                message: Some(message),
                token_delta: None,
            })
            .await
            .ok();
        }
    });
}

/// Executes before/after shell hooks inside the workspace directory
pub async fn run_hook(script: &str, cwd: &Path, timeout_ms: u64) -> Result<(), String> {
    let script = script.to_string();
    let cwd = cwd.to_path_buf();

    let fut = async move {
        let output = Command::new("bash")
            .args(["-c", &script])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| format!("Failed to execute hook shell: {}", e))?;

        if output.status.success() {
            Ok(())
        } else {
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let stderr_str = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "Hook script exited with non-zero status: {:?}.\nStdout:\n{}\nStderr:\n{}",
                output.status.code(),
                stdout_str.trim(),
                stderr_str.trim()
            ))
        }
    };

    match timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(res) => res,
        Err(_) => Err(format!("Hook script timed out after {}ms", timeout_ms)),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn render_hook_script(
    script: &str,
    settings: &Settings,
    issue: &Issue,
    attempt: usize,
) -> Result<String, String> {
    let mut jinja_env = minijinja::Environment::new();
    jinja_env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    jinja_env.add_filter("shell_quote", shell_quote);
    jinja_env
        .add_template("hook", script)
        .map_err(|e| format!("Hook template error: {}", e))?;

    let template = jinja_env
        .get_template("hook")
        .map_err(|e| format!("Failed to load hook template: {}", e))?;

    template
        .render(json!({
            "issue": issue,
            "attempt": attempt,
            "project_slug": settings.tracker.project_slug,
            "tracker": settings.tracker,
            "workspace": settings.workspace,
            "project_dir": settings.project_dir,
        }))
        .map_err(|e| format!("Failed to render hook template: {}", e))
}

pub async fn run_issue_hook(
    script: &str,
    cwd: &Path,
    settings: &Settings,
    issue: &Issue,
    attempt: usize,
) -> Result<(), String> {
    let rendered = render_hook_script(script, settings, issue, attempt)?;
    run_hook(&rendered, cwd, settings.hooks.timeout_ms).await
}

/// Runs one configured coding-agent session for an issue inside its workspace.
pub async fn run_agent(
    request: AgentRunRequest,
    mut stop_rx: watch::Receiver<Option<StopReason>>,
    tx: mpsc::Sender<AgentUpdate>,
) -> Result<(), String> {
    let AgentRunRequest {
        issue,
        workspace,
        settings,
        prompt_template,
        attempt,
        operator_instruction,
    } = request;
    let issue_id = issue.id.clone();

    // 1. Run before_run hook if present
    if let Some(ref hook) = settings.hooks.before_run {
        println!(
            "[Runner] Running before_run hook for issue {}",
            issue.identifier
        );
        tx.send(AgentUpdate {
            issue_id: issue_id.clone(),
            event: "preparing_workspace".to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            pid: None,
            session_id: None,
            thread_id: None,
            turn_id: None,
            turn_count: 0,
            message: Some("Running before_run workspace hook".to_string()),
            token_delta: None,
        })
        .await
        .ok();

        if let Err(e) = run_issue_hook(hook, &workspace, &settings, &issue, attempt).await {
            return Err(format!("before_run hook failed: {}", e));
        }
    }

    // 2. Build template prompt
    let mut jinja_env = minijinja::Environment::new();
    jinja_env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    jinja_env
        .add_template("prompt", &prompt_template)
        .map_err(|e| format!("Jinja template error: {}", e))?;

    let template = jinja_env
        .get_template("prompt")
        .map_err(|e| format!("Failed to load template: {}", e))?;

    let agent_name = match settings.codex.command.as_str() {
        c if c.contains("agy") || c.contains("antigravity") => "Antigravity",
        c if c.contains("kiro") => "Kiro",
        c if c.contains("claude") => "Claude Code",
        c if c.contains("pi") => "Pi",
        c if c.contains("codex") => "Codex",
        _ => "Agent",
    };

    let mut prompt = template
        .render(json!({
            "issue": issue,
            "attempt": attempt,
            "agent_name": agent_name,
            "operator_instruction": operator_instruction.as_deref(),
        }))
        .map_err(|e| format!("Failed to render prompt: {}", e))?;

    if let Some(instruction) = operator_instruction.filter(|value| !value.trim().is_empty()) {
        prompt.push_str("\n\n### Operator guidance\n\n");
        prompt.push_str(instruction.trim());
    }

    // 3. Launch the subprocess
    tx.send(AgentUpdate {
        issue_id: issue_id.clone(),
        event: "launching_agent_process".to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        pid: None,
        session_id: None,
        thread_id: None,
        turn_id: None,
        turn_count: 0,
        message: Some("Launching coding agent subprocess".to_string()),
        token_delta: None,
    })
    .await
    .ok();

    let shell_command = if settings.codex.protocol == "oneshot-arg" {
        format!("exec {} \"$1\"", settings.codex.command)
    } else {
        format!("exec {}", settings.codex.command)
    };
    let mut command = Command::new("bash");
    command
        .args(["-lc", &shell_command, "skrvm-agent"])
        .current_dir(&workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if settings.codex.protocol == "oneshot-arg" {
        command.arg(&prompt);
    }

    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to start agent command: {}", e))?;

    let pid = child.id();
    if let Some(stderr) = child.stderr.take() {
        forward_output(stderr, "stderr", issue_id.clone(), tx.clone());
    }

    if settings.codex.protocol == "oneshot" || settings.codex.protocol == "oneshot-arg" {
        let mut stdin = child.stdin.take().ok_or("Failed to capture child stdin")?;
        if settings.codex.protocol == "oneshot" {
            stdin
                .write_all(prompt.as_bytes())
                .await
                .map_err(|e| format!("Failed to write prompt to one-shot agent: {}", e))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("Failed to flush one-shot agent stdin: {}", e))?;
        }
        drop(stdin);

        if let Some(stdout) = child.stdout.take() {
            forward_output(stdout, "stdout", issue_id.clone(), tx.clone());
        }

        tx.send(AgentUpdate {
            issue_id: issue_id.clone(),
            event: "session_started".to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            pid,
            session_id: Some(format!("oneshot-{}", issue_id)),
            thread_id: None,
            turn_id: None,
            turn_count: 1,
            message: Some("Launched one-shot agent process".to_string()),
            token_delta: None,
        })
        .await
        .ok();

        let turn_timeout = Duration::from_millis(settings.codex.turn_timeout_ms);
        let status = tokio::select! {
            result = timeout(turn_timeout, child.wait()) => match result {
                Ok(Ok(status)) => status,
                Ok(Err(e)) => return Err(format!("One-shot agent execution failed: {}", e)),
                Err(_) => {
                    child.kill().await.ok();
                    return Err("One-shot agent execution timed out".to_string());
                }
            },
            changed = stop_rx.changed() => {
                child.kill().await.ok();
                let reason = changed
                    .ok()
                    .and_then(|_| *stop_rx.borrow())
                    .unwrap_or(StopReason::Ineligible);
                return Err(reason.error_code().to_string());
            }
        };

        if status.success() {
            tx.send(AgentUpdate {
                issue_id: issue_id.clone(),
                event: "turn_completed".to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                pid,
                session_id: Some(format!("oneshot-{}", issue_id)),
                thread_id: None,
                turn_id: None,
                turn_count: 1,
                message: Some("One-shot agent completed successfully".to_string()),
                token_delta: None,
            })
            .await
            .ok();
        } else {
            tx.send(AgentUpdate {
                issue_id: issue_id.clone(),
                event: "turn_failed".to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                pid,
                session_id: Some(format!("oneshot-{}", issue_id)),
                thread_id: None,
                turn_id: None,
                turn_count: 1,
                message: Some(format!(
                    "One-shot agent exited with status: {:?}",
                    status.code()
                )),
                token_delta: None,
            })
            .await
            .ok();
            return Err(format!(
                "One-shot agent exited with status: {:?}",
                status.code()
            ));
        }
    } else {
        let mut stdin = child.stdin.take().ok_or("Failed to capture child stdin")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("Failed to capture child stdout")?;
        let mut reader = BufReader::new(stdout).lines();

        // 4. Perform JSON-RPC handshake
        // 4a. Initialize
        let init_req = json!({
            "method": "initialize",
            "id": 1,
            "params": {
                "capabilities": {
                    "experimentalApi": true
                },
                "clientInfo": {
                    "name": "skrvm-orchestrator",
                    "title": "Skrvm Orchestrator",
                    "version": "0.1.0"
                }
            }
        });

        write_json_rpc(&mut stdin, &init_req).await?;

        // Await response 1
        let init_res = read_next_response(
            &mut reader,
            "initialization",
            settings.codex.read_timeout_ms,
            &mut stop_rx,
        )
        .await?;

        if init_res["error"].is_object() {
            return Err(format!("Initialize error: {}", init_res["error"]));
        }

        // Send initialized
        let initialized_notify = json!({
            "method": "initialized",
            "params": {}
        });
        write_json_rpc(&mut stdin, &initialized_notify).await?;

        // 4b. Start Thread
        let dynamic_tools = dynamic_tools(&settings);
        let thread_req = json!({
            "method": "thread/start",
            "id": 2,
            "params": {
                "approvalPolicy": settings.codex.approval_policy,
                "sandbox": settings.codex.thread_sandbox,
                "cwd": workspace.to_string_lossy().to_string(),
                "dynamicTools": dynamic_tools
            }
        });

        write_json_rpc(&mut stdin, &thread_req).await?;

        // Await response 2
        let thread_res = read_next_response(
            &mut reader,
            "thread creation",
            settings.codex.read_timeout_ms,
            &mut stop_rx,
        )
        .await?;

        let thread_id = thread_res["result"]["thread"]["id"]
            .as_str()
            .ok_or_else(|| format!("Invalid thread start payload: {:?}", thread_res))?
            .to_string();

        // 4c. Start Turn
        let turn_req = json!({
            "method": "turn/start",
            "id": 3,
            "params": {
                "threadId": thread_id,
                "input": [
                    {
                        "type": "text",
                        "text": prompt
                    }
                ],
                "cwd": workspace.to_string_lossy().to_string(),
                "title": format!("{}: {}", issue.identifier, issue.title),
                "approvalPolicy": settings.codex.approval_policy,
                "sandboxPolicy": settings.codex.turn_sandbox_policy
            }
        });

        write_json_rpc(&mut stdin, &turn_req).await?;

        // Await response 3
        let turn_res = read_next_response(
            &mut reader,
            "turn start",
            settings.codex.read_timeout_ms,
            &mut stop_rx,
        )
        .await?;

        let turn_id = turn_res["result"]["turn"]["id"]
            .as_str()
            .ok_or_else(|| format!("Invalid turn start payload: {:?}", turn_res))?
            .to_string();

        let session_id = format!("{}-{}", thread_id, turn_id);

        // 5. Broadcast session started
        tx.send(AgentUpdate {
            issue_id: issue_id.clone(),
            event: "session_started".to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            pid,
            session_id: Some(session_id.clone()),
            thread_id: Some(thread_id.clone()),
            turn_id: Some(turn_id.clone()),
            turn_count: 1,
            message: Some("App-server handshake successful".to_string()),
            token_delta: None,
        })
        .await
        .ok();

        // 6. Streaming turn reader loop
        let turn_count = 1;
        let turn_timeout = Duration::from_millis(settings.codex.turn_timeout_ms);
        let turn_started = std::time::Instant::now();
        let mut last_activity = std::time::Instant::now();

        loop {
            if turn_started.elapsed() > turn_timeout {
                return Err("Turn execution timed out".to_string());
            }
            if settings.codex.stall_timeout_ms > 0
                && last_activity.elapsed() > Duration::from_millis(settings.codex.stall_timeout_ms)
            {
                return Err("Agent produced no output before the stall timeout".to_string());
            }

            // Read next line with timeout
            let line_res = tokio::select! {
                result = timeout(Duration::from_millis(1000), reader.next_line()) => {
                    match result {
                        Ok(Ok(Some(line))) => {
                            last_activity = std::time::Instant::now();
                            Ok(Some(line))
                        }
                        Ok(Ok(None)) => Ok(None),
                        Ok(Err(e)) => Err(format!("Read stream error: {}", e)),
                        Err(_) => Ok(Some(String::new())),
                    }
                }
                changed = stop_rx.changed() => {
                    let reason = changed
                        .ok()
                        .and_then(|_| *stop_rx.borrow())
                        .unwrap_or(StopReason::Ineligible);
                    return Err(reason.error_code().to_string());
                }
            };

            let line = match line_res? {
                Some(line) => line,
                None => return Err("App-server exited before completing the turn".to_string()),
            };

            if line.trim().is_empty() {
                continue;
            }

            let msg: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => {
                    // Non-JSON output (stderr/diagnostic)
                    continue;
                }
            };

            // Handle JSON-RPC method callbacks from app-server
            if let Some(method) = msg["method"].as_str() {
                match method {
                    "turn/completed" => {
                        tx.send(AgentUpdate {
                            issue_id: issue_id.clone(),
                            event: "turn_completed".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pid,
                            session_id: Some(session_id.clone()),
                            thread_id: Some(thread_id.clone()),
                            turn_id: Some(turn_id.clone()),
                            turn_count,
                            message: Some("Turn completed successfully".to_string()),
                            token_delta: extract_token_delta(&msg),
                        })
                        .await
                        .ok();
                        break;
                    }
                    "turn/failed" | "turn/cancelled" => {
                        let err_msg = msg["params"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Unknown failure");
                        tx.send(AgentUpdate {
                            issue_id: issue_id.clone(),
                            event: "turn_failed".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pid,
                            session_id: Some(session_id.clone()),
                            thread_id: Some(thread_id.clone()),
                            turn_id: Some(turn_id.clone()),
                            turn_count,
                            message: Some(format!("Turn failed: {}", err_msg)),
                            token_delta: extract_token_delta(&msg),
                        })
                        .await
                        .ok();
                        return Err(format!("Turn failed: {}", err_msg));
                    }
                    "item/commandExecution/requestApproval" | "execCommandApproval" => {
                        let id = &msg["id"];
                        println!("[Runner] Auto-approving command execution approval request");
                        let decision = if method == "execCommandApproval" {
                            "approved_for_session"
                        } else {
                            "acceptForSession"
                        };
                        let approve_res = json!({
                            "id": id,
                            "result": { "decision": decision }
                        });
                        write_json_rpc(&mut stdin, &approve_res).await?;

                        tx.send(AgentUpdate {
                            issue_id: issue_id.clone(),
                            event: "approval_auto_approved".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pid,
                            session_id: Some(session_id.clone()),
                            thread_id: Some(thread_id.clone()),
                            turn_id: Some(turn_id.clone()),
                            turn_count,
                            message: Some(format!(
                                "Auto-approved command execution: {}",
                                msg["params"]["command"].as_str().unwrap_or("")
                            )),
                            token_delta: None,
                        })
                        .await
                        .ok();
                    }
                    "item/fileChange/requestApproval" | "applyPatchApproval" => {
                        let id = &msg["id"];
                        println!("[Runner] Auto-approving patch/file change approval request");
                        let decision = if method == "applyPatchApproval" {
                            "approved_for_session"
                        } else {
                            "acceptForSession"
                        };
                        let approve_res = json!({
                            "id": id,
                            "result": { "decision": decision }
                        });
                        write_json_rpc(&mut stdin, &approve_res).await?;

                        tx.send(AgentUpdate {
                            issue_id: issue_id.clone(),
                            event: "approval_auto_approved".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pid,
                            session_id: Some(session_id.clone()),
                            thread_id: Some(thread_id.clone()),
                            turn_id: Some(turn_id.clone()),
                            turn_count,
                            message: Some("Auto-approved file patch/change".to_string()),
                            token_delta: None,
                        })
                        .await
                        .ok();
                    }
                    "item/tool/requestUserInput" => {
                        // Stalls turns immediately under high-trust non-interactive configurations
                        tx.send(AgentUpdate {
                            issue_id: issue_id.clone(),
                            event: "turn_input_required".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pid,
                            session_id: Some(session_id.clone()),
                            thread_id: Some(thread_id.clone()),
                            turn_id: Some(turn_id.clone()),
                            turn_count,
                            message: Some("Operator manual input required".to_string()),
                            token_delta: None,
                        })
                        .await
                        .ok();

                        // Exit turn loop with input required state
                        return Err("turn_input_required".to_string());
                    }
                    "item/tool/call" => {
                        let id = &msg["id"];
                        let tool_name = msg["params"]["name"].as_str().unwrap_or("");
                        let arguments = &msg["params"]["arguments"];

                        let result = if tool_name == "linear_graphql" {
                            let query = arguments["query"].as_str().unwrap_or("");
                            let vars = arguments["variables"].clone();

                            match execute_linear_graphql(&settings, query, vars).await {
                                Ok(output) => json!({
                                    "success": true,
                                    "output": output,
                                    "contentItems": [{"type": "inputText", "text": output}]
                                }),
                                Err(e) => json!({
                                    "success": false,
                                    "output": format!("Linear GraphQL tool error: {}", e),
                                    "contentItems": [{"type": "inputText", "text": format!("Error: {}", e)}]
                                }),
                            }
                        } else if tool_name == "gitlab_api" {
                            let method = arguments["method"].as_str().unwrap_or("GET");
                            let path = arguments["path"].as_str().unwrap_or("");
                            let body = arguments["body"].clone();

                            match execute_gitlab_api(&settings, method, path, body).await {
                                Ok(output) => json!({
                                    "success": true,
                                    "output": output,
                                    "contentItems": [{"type": "inputText", "text": output}]
                                }),
                                Err(e) => json!({
                                    "success": false,
                                    "output": format!("GitLab API tool error: {}", e),
                                    "contentItems": [{"type": "inputText", "text": format!("Error: {}", e)}]
                                }),
                            }
                        } else {
                            json!({
                                "success": false,
                                "output": format!("Unsupported tool: {}", tool_name),
                                "contentItems": [{"type": "inputText", "text": "Unsupported tool"}]
                            })
                        };

                        let tool_reply = json!({
                            "id": id,
                            "result": result
                        });
                        write_json_rpc(&mut stdin, &tool_reply).await?;
                    }
                    _ => {}
                }
            }
        }

        // 7. Cleanup active child process cleanly
        let stop_notify = json!({
            "method": "thread/stop",
            "params": {
                "threadId": thread_id
            }
        });
        write_json_rpc(&mut stdin, &stop_notify).await.ok();
        child.kill().await.ok();
    }

    // 8. Run after_run hook if configured
    if let Some(ref hook) = settings.hooks.after_run {
        println!(
            "[Runner] Running after_run hook for issue {}",
            issue.identifier
        );
        tx.send(AgentUpdate {
            issue_id: issue_id.clone(),
            event: "publishing_workspace".to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            pid: None,
            session_id: None,
            thread_id: None,
            turn_id: None,
            turn_count: 0,
            message: Some("Running after_run workspace hook".to_string()),
            token_delta: None,
        })
        .await
        .ok();

        if let Err(e) = run_issue_hook(hook, &workspace, &settings, &issue, attempt).await {
            return Err(format!("after_run hook failed: {}", e));
        }
    }

    Ok(())
}

fn dynamic_tools(settings: &Settings) -> Vec<serde_json::Value> {
    match settings.tracker.kind.as_str() {
        "linear" => vec![json!({
            "name": "linear_graphql",
            "description": "Execute a GraphQL request against the configured Linear workspace.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "variables": { "type": ["object", "null"], "additionalProperties": true }
                }
            }
        })],
        "gitlab" => vec![json!({
            "name": "gitlab_api",
            "description": "Execute a REST request against the configured GitLab instance.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "method": { "type": "string" },
                    "path": { "type": "string" },
                    "body": { "type": ["object", "null"], "additionalProperties": true }
                }
            }
        })],
        _ => Vec::new(),
    }
}

/// Helper to write line-delimited JSON-RPC message to process stdin
async fn write_json_rpc(
    stdin: &mut tokio::process::ChildStdin,
    value: &serde_json::Value,
) -> Result<(), String> {
    let mut payload =
        serde_json::to_string(value).map_err(|e| format!("Failed to serialize JSON-RPC: {}", e))?;
    payload.push('\n');

    stdin
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| format!("Failed to write JSON-RPC stdio: {}", e))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("Failed to flush JSON-RPC stdio: {}", e))?;

    Ok(())
}

/// Helper to read the next standard response from the process stdout, bypassing any async notifications
async fn read_next_response(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    context: &str,
    timeout_ms: u64,
    stop_rx: &mut watch::Receiver<Option<StopReason>>,
) -> Result<serde_json::Value, String> {
    loop {
        let line = tokio::select! {
            result = timeout(Duration::from_millis(timeout_ms.max(1)), reader.next_line()) => {
                result
                    .map_err(|_| format!("App-server timed out during {}", context))?
                    .map_err(|e| format!("{} read failed: {}", context, e))?
                    .ok_or_else(|| format!("App-server exited during {}", context))?
            }
            changed = stop_rx.changed() => {
                let reason = changed
                    .ok()
                    .and_then(|_| *stop_rx.borrow())
                    .unwrap_or(StopReason::Ineligible);
                return Err(reason.error_code().to_string());
            }
        };

        if line.trim().is_empty() {
            continue;
        }

        let msg: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                // Ignore non-JSON output (e.g. debugging/diagnostic text) during handshake
                continue;
            }
        };

        // If it's a notification/request (has "method" field), ignore/log it and keep reading
        if msg.get("method").is_some() {
            println!(
                "[Runner] Skipping asynchronous message during handshake ({}): {:?}",
                context, msg
            );
            continue;
        }

        return Ok(msg);
    }
}

/// Helper to extract token usage delta from response completed events
fn extract_token_delta(msg: &serde_json::Value) -> Option<TokenDelta> {
    // Attempt to extract from thread/tokenUsage/updated structure if available
    let usage = &msg["params"]["usage"];
    if usage.is_object() {
        let input = usage["input_tokens"]
            .as_i64()
            .or_else(|| usage["input"].as_i64())
            .unwrap_or(0);
        let output = usage["output_tokens"]
            .as_i64()
            .or_else(|| usage["output"].as_i64())
            .unwrap_or(0);
        let total = usage["total_tokens"]
            .as_i64()
            .or_else(|| usage["total"].as_i64())
            .unwrap_or(input + output);
        Some(TokenDelta {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total,
        })
    } else {
        None
    }
}

/// Runs standard raw GraphQL queries using Skrvm's internal configured Linear credentials
async fn execute_linear_graphql(
    settings: &Settings,
    query: &str,
    variables: serde_json::Value,
) -> Result<String, String> {
    let client = reqwest::Client::new();
    let api_key = settings
        .tracker
        .api_key
        .as_deref()
        .ok_or("Linear API Key is missing")?;

    let payload = json!({
        "query": query,
        "variables": variables
    });

    let res = client
        .post(&settings.tracker.endpoint)
        .header("Authorization", api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Linear request failure: {}", e))?;

    if !res.status().is_success() {
        return Err(format!(
            "Linear API request failed with HTTP status: {}",
            res.status()
        ));
    }

    let text = res
        .text()
        .await
        .map_err(|e| format!("Failed to decode response body: {}", e))?;

    Ok(text)
}

/// Runs standard GitLab REST API calls using Skrvm's configured GitLab credentials
async fn execute_gitlab_api(
    settings: &Settings,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> Result<String, String> {
    let client = reqwest::Client::new();

    let gitlab_token = settings
        .tracker
        .api_key
        .as_deref()
        .ok_or("GitLab API token is missing")?;

    let endpoint = settings.tracker.endpoint.trim_end_matches('/');
    let gitlab_endpoint = if endpoint.ends_with("/api/v4") {
        endpoint.to_string()
    } else {
        format!("{}/api/v4", endpoint)
    };

    let mut clean_path = path.trim();
    if clean_path.starts_with('/') {
        clean_path = &clean_path[1..];
    }

    let url = format!("{}/{}", gitlab_endpoint.trim_end_matches('/'), clean_path);

    let method_type = match method.to_uppercase().as_str() {
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "PATCH" => reqwest::Method::PATCH,
        "DELETE" => reqwest::Method::DELETE,
        _ => reqwest::Method::GET,
    };

    let mut req = client
        .request(method_type, &url)
        .header("Content-Type", "application/json");
    if gitlab_token.starts_with("Bearer ") {
        req = req.header("Authorization", gitlab_token);
    } else {
        req = req.header("PRIVATE-TOKEN", gitlab_token);
    }

    if body.is_object() {
        req = req.json(&body);
    }

    let res = req
        .send()
        .await
        .map_err(|e| format!("GitLab API request failure: {}", e))?;

    if !res.status().is_success() {
        return Err(format!(
            "GitLab API request failed with HTTP status: {}",
            res.status()
        ));
    }

    let text = res
        .text()
        .await
        .map_err(|e| format!("Failed to decode response body: {}", e))?;

    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    fn test_issue() -> Issue {
        Issue {
            id: "13".to_string(),
            identifier: "13".to_string(),
            title: "chore(deps): bump actions/checkout from 4 to 6".to_string(),
            description: Some("Test description".to_string()),
            priority: Some(3),
            state: "Todo".to_string(),
            branch_name: None,
            url: None,
            assignee_id: None,
            blocked_by: vec![],
            labels: vec![],
            assigned_to_worker: true,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn test_render_hook_script_with_issue_and_project_slug() {
        let mut settings = Settings::default();
        settings.tracker.project_slug = "drew-simmons/skrvm".to_string();

        let rendered = render_hook_script(
            "git clone git@github.com:{{ project_slug }}.git . && git checkout -b skrvm-{{ issue.identifier }}",
            &settings,
            &test_issue(),
            0,
        )
        .unwrap();

        assert_eq!(
            rendered,
            "git clone git@github.com:drew-simmons/skrvm.git . && git checkout -b skrvm-13"
        );
    }

    #[test]
    fn test_render_hook_script_shell_quotes_tracker_values() {
        let mut settings = Settings::default();
        settings.project_dir = Some("/tmp/project's root".to_string());
        let mut issue = test_issue();
        issue.branch_name = Some("feature/test; echo pwn".to_string());

        let rendered = render_hook_script(
            "git clone {{ project_dir | shell_quote }} . && git switch -c {{ issue.branch_name | shell_quote }}",
            &settings,
            &issue,
            0,
        )
        .unwrap();

        assert_eq!(
            rendered,
            r#"git clone '/tmp/project'"'"'s root' . && git switch -c 'feature/test; echo pwn'"#
        );
    }

    #[tokio::test]
    async fn test_execute_gitlab_api() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Spawn mock GitLab server task
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let n = socket.read(&mut buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&buf[..n]);
            let req_str_lower = req_str.to_lowercase();

            // Assert headers and path
            assert!(req_str_lower.contains("private-token: mock-test-token"));
            assert!(req_str.contains("POST /api/v4/projects/123/issues HTTP/1.1"));
            assert!(req_str.contains("{\"title\":\"hello\"}"));

            // Respond with HTTP 200
            let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{\"status\":\"created\"}";
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let settings = Settings {
            tracker: crate::config::TrackerConfig {
                kind: "gitlab".to_string(),
                endpoint: format!("http://127.0.0.1:{}", port),
                api_key: Some("mock-test-token".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let res = execute_gitlab_api(
            &settings,
            "POST",
            "projects/123/issues",
            json!({"title": "hello"}),
        )
        .await;
        assert!(res.is_ok());
        let body = res.unwrap();
        assert_eq!(body, "{\"status\":\"created\"}");
    }

    #[tokio::test]
    async fn test_run_agent_stdio_handshake() {
        // Create temp workspace directory safely
        let mut workspace = std::env::temp_dir();
        workspace.push(format!(
            "skrvm_agent_test_{}",
            chrono::Utc::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&workspace).unwrap();

        // Write the mock agent bash script
        let script_path = workspace.join("mock_agent.sh");
        {
            let mut file = File::create(&script_path).unwrap();
            let script_content = r#"#!/bin/bash
read -r line # Read initialize
echo '{"id":1,"result":{"capabilities":{}}}'
read -r line # Read initialized
read -r line # Read thread/start
echo '{"id":2,"result":{"thread":{"id":"test-thread-id"}}}'
read -r line # Read turn/start
echo '{"id":3,"result":{"turn":{"id":"test-turn-id"}}}'
sleep 0.1
echo '{"method":"turn/completed","params":{"usage":{"input_tokens":120,"output_tokens":80}}}'
"#;
            file.write_all(script_content.as_bytes()).unwrap();
        }

        // Make script executable (on unix systems)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();
        }

        // Setup settings with the mock command
        let mut settings = Settings::default();
        settings.codex.command = format!("bash {:?}", script_path);
        settings.workspace.root = workspace.to_string_lossy().to_string();

        let issue = Issue {
            id: "test-issue-123".to_string(),
            identifier: "TEST-101".to_string(),
            title: "Test Issue Title".to_string(),
            description: Some("Test description".to_string()),
            priority: Some(3),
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

        let (tx, mut rx) = mpsc::channel(100);
        let prompt_template =
            "You are a helpful coding assistant. Solve this issue: {{ issue.title }}".to_string();

        let (_stop_tx, stop_rx) = watch::channel(None);
        let runner_res = run_agent(
            AgentRunRequest {
                issue,
                workspace: workspace.clone(),
                settings,
                prompt_template,
                attempt: 0,
                operator_instruction: None,
            },
            stop_rx,
            tx,
        )
        .await;

        assert!(runner_res.is_ok());

        // Drain channel and verify events
        let mut events = Vec::new();
        while let Some(update) = rx.recv().await {
            events.push(update);
        }

        // Verify events were broadcast correctly
        assert!(events.iter().any(|e| e.event == "session_started"));
        assert!(events.iter().any(|e| e.event == "turn_completed"));

        let final_update = events.iter().find(|e| e.event == "turn_completed").unwrap();
        assert_eq!(final_update.turn_count, 1);
        let delta = final_update.token_delta.as_ref().unwrap();
        assert_eq!(delta.input_tokens, 120);
        assert_eq!(delta.output_tokens, 80);

        // Cleanup
        std::fs::remove_dir_all(&workspace).ok();
    }

    #[tokio::test]
    async fn test_run_agent_stdio_handshake_with_notifications() {
        // Create temp workspace directory safely
        let mut workspace = std::env::temp_dir();
        workspace.push(format!(
            "skrvm_agent_notification_test_{}",
            chrono::Utc::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&workspace).unwrap();

        // Write the mock agent bash script with background notifications and diagnostic lines
        let script_path = workspace.join("mock_agent.sh");
        {
            let mut file = File::create(&script_path).unwrap();
            let script_content = r#"#!/bin/bash
echo 'Starting up mock server...'
echo '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
read -r line # Read initialize
echo '{"id":1,"result":{"capabilities":{}}}'
read -r line # Read initialized
echo '{"method":"someOtherNotification","params":{}}'
read -r line # Read thread/start
echo '{"id":2,"result":{"thread":{"id":"test-thread-id"}}}'
echo '{"method":"anotherNotificationBeforeTurn","params":{}}'
read -r line # Read turn/start
echo '{"id":3,"result":{"turn":{"id":"test-turn-id"}}}'
sleep 0.1
echo '{"method":"turn/completed","params":{"usage":{"input_tokens":120,"output_tokens":80}}}'
"#;
            file.write_all(script_content.as_bytes()).unwrap();
        }

        // Make script executable (on unix systems)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();
        }

        // Setup settings with the mock command
        let mut settings = Settings::default();
        settings.codex.command = format!("bash {:?}", script_path);
        settings.workspace.root = workspace.to_string_lossy().to_string();

        let issue = Issue {
            id: "test-issue-123-notif".to_string(),
            identifier: "TEST-102".to_string(),
            title: "Test Issue with Notifications".to_string(),
            description: Some("Test description".to_string()),
            priority: Some(3),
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

        let (tx, mut rx) = mpsc::channel(100);
        let prompt_template =
            "You are a helpful coding assistant. Solve this issue: {{ issue.title }}".to_string();

        let (_stop_tx, stop_rx) = watch::channel(None);
        let runner_res = run_agent(
            AgentRunRequest {
                issue,
                workspace: workspace.clone(),
                settings,
                prompt_template,
                attempt: 0,
                operator_instruction: None,
            },
            stop_rx,
            tx,
        )
        .await;

        assert!(runner_res.is_ok());

        // Drain channel and verify events
        let mut events = Vec::new();
        while let Some(update) = rx.recv().await {
            events.push(update);
        }

        // Verify events were broadcast correctly
        assert!(events.iter().any(|e| e.event == "session_started"));
        assert!(events.iter().any(|e| e.event == "turn_completed"));

        let final_update = events.iter().find(|e| e.event == "turn_completed").unwrap();
        assert_eq!(final_update.turn_count, 1);
        let delta = final_update.token_delta.as_ref().unwrap();
        assert_eq!(delta.input_tokens, 120);
        assert_eq!(delta.output_tokens, 80);

        // Cleanup
        std::fs::remove_dir_all(&workspace).ok();
    }

    #[tokio::test]
    async fn test_run_agent_oneshot_execution() {
        // Create temp workspace directory safely
        let mut workspace = std::env::temp_dir();
        workspace.push(format!(
            "skrvm_agent_oneshot_test_{}",
            chrono::Utc::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&workspace).unwrap();

        // Write the mock one-shot bash script
        let script_path = workspace.join("mock_oneshot.sh");
        {
            let mut file = File::create(&script_path).unwrap();
            let script_content = r#"#!/bin/bash
# Read prompt from stdin and do nothing
cat > /dev/null
# Exit successfully
exit 0
"#;
            file.write_all(script_content.as_bytes()).unwrap();
        }

        // Make script executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();
        }

        // Setup settings with the mock command and oneshot protocol
        let mut settings = Settings::default();
        settings.codex.command = format!("bash {:?}", script_path);
        settings.codex.protocol = "oneshot".to_string();
        settings.workspace.root = workspace.to_string_lossy().to_string();

        let issue = Issue {
            id: "test-issue-oneshot".to_string(),
            identifier: "TEST-103".to_string(),
            title: "Test One-Shot Issue".to_string(),
            description: Some("Test description".to_string()),
            priority: Some(3),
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

        let (tx, mut rx) = mpsc::channel(100);
        let prompt_template =
            "You are a helpful coding assistant. Solve this issue: {{ issue.title }}".to_string();

        let (_stop_tx, stop_rx) = watch::channel(None);
        let runner_res = run_agent(
            AgentRunRequest {
                issue,
                workspace: workspace.clone(),
                settings,
                prompt_template,
                attempt: 0,
                operator_instruction: None,
            },
            stop_rx,
            tx,
        )
        .await;

        assert!(runner_res.is_ok());

        // Drain channel and verify events
        let mut events = Vec::new();
        while let Some(update) = rx.recv().await {
            events.push(update);
        }

        // Verify events were broadcast correctly
        assert!(events.iter().any(|e| e.event == "session_started"));
        assert!(events.iter().any(|e| e.event == "turn_completed"));

        // Cleanup
        std::fs::remove_dir_all(&workspace).ok();
    }

    #[tokio::test]
    async fn test_run_agent_stops_cancelled_process() {
        let workspace = std::env::temp_dir().join(format!(
            "skrvm_agent_cancel_test_{}",
            chrono::Utc::now().timestamp_millis()
        ));
        std::fs::create_dir_all(&workspace).unwrap();

        let mut settings = Settings::default();
        settings.codex.command = "sleep 30".to_string();
        settings.codex.protocol = "oneshot".to_string();
        settings.workspace.root = workspace.to_string_lossy().to_string();

        let (tx, _rx) = mpsc::channel(100);
        let (stop_tx, stop_rx) = watch::channel(None);
        let task = tokio::spawn(run_agent(
            AgentRunRequest {
                issue: test_issue(),
                workspace: workspace.clone(),
                settings,
                prompt_template: "Work on {{ issue.title }}".to_string(),
                attempt: 0,
                operator_instruction: None,
            },
            stop_rx,
            tx,
        ));

        tokio::time::sleep(Duration::from_millis(100)).await;
        stop_tx.send(Some(StopReason::Terminal)).unwrap();

        let error = timeout(Duration::from_secs(2), task)
            .await
            .expect("runner did not stop")
            .unwrap()
            .unwrap_err();
        assert_eq!(error, StopReason::Terminal.error_code());

        std::fs::remove_dir_all(&workspace).ok();
    }
}

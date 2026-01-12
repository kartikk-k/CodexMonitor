use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use git2::{DiffOptions, Repository, Status, StatusOptions, Tree};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize, Clone)]
struct GitFileStatus {
    path: String,
    status: String,
    additions: i64,
    deletions: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct GitFileDiff {
    path: String,
    diff: String,
}

fn normalize_git_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn diff_stats_for_path(
    repo: &Repository,
    head_tree: Option<&Tree>,
    path: &str,
    include_index: bool,
    include_workdir: bool,
) -> Result<(i64, i64), git2::Error> {
    let mut additions = 0i64;
    let mut deletions = 0i64;

    if include_index {
        let mut options = DiffOptions::new();
        options.pathspec(path).include_untracked(true);
        let diff = repo.diff_tree_to_index(head_tree, None, Some(&mut options))?;
        let stats = diff.stats()?;
        additions += stats.insertions() as i64;
        deletions += stats.deletions() as i64;
    }

    if include_workdir {
        let mut options = DiffOptions::new();
        options
            .pathspec(path)
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        let diff = repo.diff_index_to_workdir(None, Some(&mut options))?;
        let stats = diff.stats()?;
        additions += stats.insertions() as i64;
        deletions += stats.deletions() as i64;
    }

    Ok((additions, deletions))
}

fn diff_patch_to_string(patch: &mut git2::Patch) -> Result<String, git2::Error> {
    let buf = patch.to_buf()?;
    Ok(buf
        .as_str()
        .map(|value| value.to_string())
        .unwrap_or_else(|| String::from_utf8_lossy(&buf).to_string()))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct WorkspaceEntry {
    id: String,
    name: String,
    path: String,
    claude_bin: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct WorkspaceInfo {
    id: String,
    name: String,
    path: String,
    connected: bool,
    claude_bin: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ThreadInfo {
    id: String,
    workspace_id: String,
    preview: Option<String>,
    created_at: u64,
}

#[derive(Serialize, Clone)]
struct AppServerEvent {
    workspace_id: String,
    message: Value,
}

struct WorkspaceState {
    entry: WorkspaceEntry,
    threads: Vec<ThreadInfo>,
}

struct AppState {
    workspaces: Mutex<HashMap<String, WorkspaceEntry>>,
    workspace_states: Mutex<HashMap<String, WorkspaceState>>,
    storage_path: PathBuf,
}

impl AppState {
    fn load(app: &AppHandle) -> Self {
        let storage_path = app
            .path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| ".".into()))
            .join("workspaces.json");
        let workspaces = read_workspaces(&storage_path).unwrap_or_default();
        Self {
            workspaces: Mutex::new(workspaces),
            workspace_states: Mutex::new(HashMap::new()),
            storage_path,
        }
    }
}

fn read_workspaces(path: &PathBuf) -> Result<HashMap<String, WorkspaceEntry>, String> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let data = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let list: Vec<WorkspaceEntry> = serde_json::from_str(&data).map_err(|e| e.to_string())?;
    Ok(list.into_iter().map(|entry| (entry.id.clone(), entry)).collect())
}

fn write_workspaces(path: &PathBuf, entries: &[WorkspaceEntry]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_string_pretty(entries).map_err(|e| e.to_string())?;
    std::fs::write(path, data).map_err(|e| e.to_string())
}

fn get_threads_path(storage_path: &PathBuf, workspace_id: &str) -> PathBuf {
    storage_path
        .parent()
        .unwrap_or(storage_path)
        .join(format!("threads_{}.json", workspace_id))
}

fn read_threads(storage_path: &PathBuf, workspace_id: &str) -> Vec<ThreadInfo> {
    let path = get_threads_path(storage_path, workspace_id);
    if !path.exists() {
        return Vec::new();
    }
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|data| serde_json::from_str(&data).ok())
        .unwrap_or_default()
}

fn write_threads(storage_path: &PathBuf, workspace_id: &str, threads: &[ThreadInfo]) -> Result<(), String> {
    let path = get_threads_path(storage_path, workspace_id);
    let data = serde_json::to_string_pretty(threads).map_err(|e| e.to_string())?;
    std::fs::write(path, data).map_err(|e| e.to_string())
}

/// Convert Claude Code NDJSON message to app-server event format
fn convert_claude_message_to_event(
    workspace_id: &str,
    thread_id: &str,
    msg: &Value,
    item_counter: &mut u64,
) -> Vec<Value> {
    let mut events = Vec::new();
    let msg_type = msg.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match msg_type {
        "system" => {
            // System init message - extract model info
            if let Some(model) = msg.get("model") {
                events.push(json!({
                    "method": "claude/systemInit",
                    "params": {
                        "threadId": thread_id,
                        "model": model,
                        "sessionId": msg.get("session_id"),
                    }
                }));
            }
        }
        "assistant" => {
            // Assistant response - convert to agent message
            let content = msg.get("content").and_then(|c| c.as_array());
            if let Some(content_blocks) = content {
                for block in content_blocks {
                    let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    match block_type {
                        "text" => {
                            let text = block.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            let item_id = format!("msg-{}", *item_counter);
                            *item_counter += 1;

                            // Emit item started
                            events.push(json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "agentMessage",
                                    }
                                }
                            }));

                            // Emit message delta
                            events.push(json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "threadId": thread_id,
                                    "itemId": item_id,
                                    "delta": text,
                                }
                            }));

                            // Emit item completed
                            events.push(json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "agentMessage",
                                        "text": text,
                                    }
                                }
                            }));
                        }
                        "tool_use" => {
                            let tool_name = block.get("name").and_then(|n| n.as_str()).unwrap_or("unknown");
                            let tool_input = block.get("input");
                            let item_id = format!("tool-{}", *item_counter);
                            *item_counter += 1;

                            events.push(json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "commandExecution",
                                        "command": [tool_name],
                                    }
                                }
                            }));

                            events.push(json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "commandExecution",
                                        "command": [tool_name],
                                        "status": "completed",
                                        "aggregatedOutput": serde_json::to_string_pretty(&tool_input).unwrap_or_default(),
                                    }
                                }
                            }));
                        }
                        "thinking" => {
                            let thinking = block.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                            let item_id = format!("reasoning-{}", *item_counter);
                            *item_counter += 1;

                            events.push(json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "reasoning",
                                    }
                                }
                            }));

                            events.push(json!({
                                "method": "item/reasoning/textDelta",
                                "params": {
                                    "threadId": thread_id,
                                    "itemId": item_id,
                                    "delta": thinking,
                                }
                            }));

                            events.push(json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": thread_id,
                                    "item": {
                                        "id": item_id,
                                        "type": "reasoning",
                                        "content": [thinking],
                                    }
                                }
                            }));
                        }
                        _ => {}
                    }
                }
            }
        }
        "stream_event" => {
            // Streaming token updates
            if let Some(event) = msg.get("event") {
                let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if event_type == "content_block_delta" {
                    if let Some(delta) = event.get("delta") {
                        let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if delta_type == "text_delta" {
                            let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            let item_id = format!("stream-{}", *item_counter);

                            events.push(json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "threadId": thread_id,
                                    "itemId": item_id,
                                    "delta": text,
                                }
                            }));
                        }
                    }
                }
            }
        }
        "result" => {
            // Final result with metrics - just log it
            events.push(json!({
                "method": "claude/result",
                "params": {
                    "threadId": thread_id,
                    "totalCostUsd": msg.get("total_cost_usd"),
                    "inputTokens": msg.get("input_tokens"),
                    "outputTokens": msg.get("output_tokens"),
                }
            }));
        }
        "user" => {
            // Tool results - usually internal
        }
        _ => {}
    }

    events
}

/// Spawn claude CLI for a single turn and stream results
async fn run_claude_turn(
    entry: &WorkspaceEntry,
    thread_id: &str,
    prompt: &str,
    model: Option<&str>,
    permission_mode: &str,
    is_resume: bool,
    app_handle: AppHandle,
) -> Result<(), String> {
    let workspace_id = entry.id.clone();
    let thread_id_clone = thread_id.to_string();

    let mut command = Command::new(entry.claude_bin.clone().unwrap_or_else(|| "claude".into()));

    // Basic flags for non-interactive mode
    command.arg("-p"); // Print mode (non-interactive)
    command.arg("--output-format").arg("stream-json");
    command.arg("--include-partial-messages");

    // Set working directory
    command.current_dir(&entry.path);

    // Session management
    if is_resume {
        command.arg("--resume").arg(thread_id);
    } else {
        command.arg("--session-id").arg(thread_id);
    }

    // Model selection
    if let Some(m) = model {
        command.arg("--model").arg(m);
    }

    // Permission mode mapping
    match permission_mode {
        "full-access" => {
            command.arg("--dangerously-skip-permissions");
        }
        "read-only" => {
            command.arg("--permission-mode").arg("plan");
        }
        _ => {
            command.arg("--permission-mode").arg("default");
        }
    }

    // Add the prompt
    command.arg(prompt);

    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());

    let mut child = command.spawn().map_err(|e| format!("Failed to spawn claude: {}", e))?;
    let stdout = child.stdout.take().ok_or("missing stdout")?;
    let stderr = child.stderr.take().ok_or("missing stderr")?;

    // Emit turn started
    let _ = app_handle.emit("app-server-event", AppServerEvent {
        workspace_id: workspace_id.clone(),
        message: json!({
            "method": "turn/started",
            "params": {
                "turn": {
                    "threadId": thread_id_clone,
                }
            }
        }),
    });

    let app_handle_stdout = app_handle.clone();
    let workspace_id_stdout = workspace_id.clone();
    let thread_id_stdout = thread_id_clone.clone();

    // Stream stdout (NDJSON)
    let stdout_handle = tauri::async_runtime::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut item_counter = 0u64;
        let mut current_message_id: Option<String> = None;

        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }

            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(err) => {
                    let _ = app_handle_stdout.emit("app-server-event", AppServerEvent {
                        workspace_id: workspace_id_stdout.clone(),
                        message: json!({
                            "method": "claude/parseError",
                            "params": { "error": err.to_string(), "raw": line }
                        }),
                    });
                    continue;
                }
            };

            // Handle stream events specially for real-time updates
            let msg_type = msg.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if msg_type == "stream_event" {
                if let Some(event) = msg.get("event") {
                    let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");

                    if event_type == "content_block_start" {
                        // Start a new message block
                        let block_type = event.get("content_block")
                            .and_then(|b| b.get("type"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("");

                        if block_type == "text" {
                            let msg_id = format!("msg-{}", item_counter);
                            item_counter += 1;
                            current_message_id = Some(msg_id.clone());

                            let _ = app_handle_stdout.emit("app-server-event", AppServerEvent {
                                workspace_id: workspace_id_stdout.clone(),
                                message: json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": thread_id_stdout,
                                        "item": {
                                            "id": msg_id,
                                            "type": "agentMessage",
                                        }
                                    }
                                }),
                            });
                        }
                    } else if event_type == "content_block_delta" {
                        if let Some(delta) = event.get("delta") {
                            let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                            if delta_type == "text_delta" {
                                let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("");
                                if let Some(ref msg_id) = current_message_id {
                                    let _ = app_handle_stdout.emit("app-server-event", AppServerEvent {
                                        workspace_id: workspace_id_stdout.clone(),
                                        message: json!({
                                            "method": "item/agentMessage/delta",
                                            "params": {
                                                "threadId": thread_id_stdout,
                                                "itemId": msg_id,
                                                "delta": text,
                                            }
                                        }),
                                    });
                                }
                            }
                        }
                    } else if event_type == "content_block_stop" {
                        // Message block completed - will be finalized when we get the full assistant message
                    }
                }
                continue;
            }

            // Handle full messages
            let events = convert_claude_message_to_event(
                &workspace_id_stdout,
                &thread_id_stdout,
                &msg,
                &mut item_counter,
            );

            for event in events {
                let _ = app_handle_stdout.emit("app-server-event", AppServerEvent {
                    workspace_id: workspace_id_stdout.clone(),
                    message: event,
                });
            }
        }
    });

    // Stream stderr
    let app_handle_stderr = app_handle.clone();
    let workspace_id_stderr = workspace_id.clone();
    let stderr_handle = tauri::async_runtime::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let _ = app_handle_stderr.emit("app-server-event", AppServerEvent {
                workspace_id: workspace_id_stderr.clone(),
                message: json!({
                    "method": "claude/stderr",
                    "params": { "message": line }
                }),
            });
        }
    });

    // Wait for the process to complete
    let status = child.wait().await.map_err(|e| e.to_string())?;

    // Wait for stream handlers
    let _ = stdout_handle.await;
    let _ = stderr_handle.await;

    // Emit turn completed
    let _ = app_handle.emit("app-server-event", AppServerEvent {
        workspace_id: workspace_id.clone(),
        message: json!({
            "method": "turn/completed",
            "params": {
                "turn": {
                    "threadId": thread_id_clone,
                }
            }
        }),
    });

    if !status.success() {
        return Err(format!("Claude process exited with status: {}", status));
    }

    Ok(())
}

#[tauri::command]
async fn list_workspaces(state: State<'_, AppState>) -> Result<Vec<WorkspaceInfo>, String> {
    let workspaces = state.workspaces.lock().await;
    let workspace_states = state.workspace_states.lock().await;
    let mut result = Vec::new();
    for entry in workspaces.values() {
        result.push(WorkspaceInfo {
            id: entry.id.clone(),
            name: entry.name.clone(),
            path: entry.path.clone(),
            claude_bin: entry.claude_bin.clone(),
            connected: workspace_states.contains_key(&entry.id),
        });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}

#[tauri::command]
async fn add_workspace(
    path: String,
    claude_bin: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<WorkspaceInfo, String> {
    let name = PathBuf::from(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Workspace")
        .to_string();
    let entry = WorkspaceEntry {
        id: Uuid::new_v4().to_string(),
        name: name.clone(),
        path: path.clone(),
        claude_bin,
    };

    // Save workspace
    {
        let mut workspaces = state.workspaces.lock().await;
        workspaces.insert(entry.id.clone(), entry.clone());
        let list: Vec<_> = workspaces.values().cloned().collect();
        write_workspaces(&state.storage_path, &list)?;
    }

    // Load existing threads for this workspace
    let threads = read_threads(&state.storage_path, &entry.id);

    // Create workspace state
    {
        let mut workspace_states = state.workspace_states.lock().await;
        workspace_states.insert(entry.id.clone(), WorkspaceState {
            entry: entry.clone(),
            threads,
        });
    }

    // Emit connected event
    let _ = app.emit("app-server-event", AppServerEvent {
        workspace_id: entry.id.clone(),
        message: json!({
            "method": "claude/connected",
            "params": { "workspaceId": entry.id.clone() }
        }),
    });

    Ok(WorkspaceInfo {
        id: entry.id,
        name: entry.name,
        path: entry.path,
        claude_bin: entry.claude_bin,
        connected: true,
    })
}

#[tauri::command]
async fn remove_workspace(
    id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    {
        let mut workspaces = state.workspaces.lock().await;
        workspaces.remove(&id);
        let list: Vec<_> = workspaces.values().cloned().collect();
        write_workspaces(&state.storage_path, &list)?;
    }

    state.workspace_states.lock().await.remove(&id);
    Ok(())
}

#[tauri::command]
async fn start_thread(
    workspace_id: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let thread_id = Uuid::new_v4().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let thread = ThreadInfo {
        id: thread_id.clone(),
        workspace_id: workspace_id.clone(),
        preview: None,
        created_at: now,
    };

    // Save thread
    {
        let mut workspace_states = state.workspace_states.lock().await;
        if let Some(ws) = workspace_states.get_mut(&workspace_id) {
            ws.threads.insert(0, thread.clone());
            write_threads(&state.storage_path, &workspace_id, &ws.threads)?;
        }
    }

    Ok(json!({
        "result": {
            "thread": {
                "id": thread_id,
                "cwd": workspace_id,
            }
        }
    }))
}

#[tauri::command]
async fn resume_thread(
    workspace_id: String,
    thread_id: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let workspace_states = state.workspace_states.lock().await;
    let ws = workspace_states.get(&workspace_id).ok_or("workspace not found")?;

    let thread = ws.threads.iter().find(|t| t.id == thread_id);

    Ok(json!({
        "result": {
            "thread": {
                "id": thread_id,
                "cwd": ws.entry.path,
                "preview": thread.and_then(|t| t.preview.clone()),
                "turns": [], // Claude Code manages its own session history
            }
        }
    }))
}

#[tauri::command]
async fn list_threads(
    workspace_id: String,
    _cursor: Option<String>,
    _limit: Option<u32>,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let workspace_states = state.workspace_states.lock().await;

    let threads = if let Some(ws) = workspace_states.get(&workspace_id) {
        ws.threads.iter().map(|t| {
            json!({
                "id": t.id,
                "cwd": ws.entry.path,
                "preview": t.preview,
                "createdAt": t.created_at,
            })
        }).collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    Ok(json!({
        "result": {
            "data": threads,
            "nextCursor": null,
        }
    }))
}

#[tauri::command]
async fn archive_thread(
    workspace_id: String,
    thread_id: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let mut workspace_states = state.workspace_states.lock().await;
    if let Some(ws) = workspace_states.get_mut(&workspace_id) {
        ws.threads.retain(|t| t.id != thread_id);
        write_threads(&state.storage_path, &workspace_id, &ws.threads)?;
    }

    Ok(json!({ "result": {} }))
}

#[tauri::command]
async fn send_user_message(
    workspace_id: String,
    thread_id: String,
    text: String,
    model: Option<String>,
    _effort: Option<String>,
    access_mode: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, String> {
    let entry = {
        let workspace_states = state.workspace_states.lock().await;
        workspace_states
            .get(&workspace_id)
            .map(|ws| ws.entry.clone())
            .ok_or("workspace not found")?
    };

    let permission_mode = access_mode.unwrap_or_else(|| "current".to_string());

    // Update thread preview with first message
    {
        let mut workspace_states = state.workspace_states.lock().await;
        if let Some(ws) = workspace_states.get_mut(&workspace_id) {
            if let Some(thread) = ws.threads.iter_mut().find(|t| t.id == thread_id) {
                if thread.preview.is_none() {
                    thread.preview = Some(text.chars().take(100).collect());
                    write_threads(&state.storage_path, &workspace_id, &ws.threads)?;
                }
            }
        }
    }

    // Run claude in the background
    let entry_clone = entry.clone();
    let thread_id_clone = thread_id.clone();
    let text_clone = text.clone();
    let model_clone = model.clone();

    tauri::async_runtime::spawn(async move {
        let _ = run_claude_turn(
            &entry_clone,
            &thread_id_clone,
            &text_clone,
            model_clone.as_deref(),
            &permission_mode,
            false, // Not a resume, it's a new message in the session
            app,
        ).await;
    });

    Ok(json!({
        "result": {
            "turn": {
                "threadId": thread_id,
            }
        }
    }))
}

#[tauri::command]
async fn start_review(
    workspace_id: String,
    thread_id: String,
    target: Value,
    _delivery: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<Value, String> {
    let entry = {
        let workspace_states = state.workspace_states.lock().await;
        workspace_states
            .get(&workspace_id)
            .map(|ws| ws.entry.clone())
            .ok_or("workspace not found")?
    };

    // Build review prompt based on target
    let prompt = match target.get("type").and_then(|t| t.as_str()) {
        Some("uncommittedChanges") => "Review the uncommitted changes in this repository".to_string(),
        Some("baseBranch") => {
            let branch = target.get("branch").and_then(|b| b.as_str()).unwrap_or("main");
            format!("Review the changes compared to branch {}", branch)
        }
        Some("commit") => {
            let sha = target.get("sha").and_then(|s| s.as_str()).unwrap_or("");
            format!("Review commit {}", sha)
        }
        Some("custom") => {
            target.get("instructions").and_then(|i| i.as_str()).unwrap_or("Review this code").to_string()
        }
        _ => "Review the current changes".to_string(),
    };

    tauri::async_runtime::spawn(async move {
        let _ = run_claude_turn(
            &entry,
            &thread_id,
            &prompt,
            None,
            "current",
            false,
            app,
        ).await;
    });

    Ok(json!({
        "result": {
            "review": {
                "threadId": thread_id,
            }
        }
    }))
}

#[tauri::command]
async fn model_list(
    _workspace_id: String,
    _state: State<'_, AppState>,
) -> Result<Value, String> {
    // Return available Claude models
    Ok(json!({
        "result": {
            "data": [
                {
                    "id": "claude-sonnet-4-20250514",
                    "model": "claude-sonnet-4-20250514",
                    "displayName": "Claude Sonnet 4",
                    "description": "Fast and capable model for most tasks",
                    "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "",
                    "isDefault": true,
                },
                {
                    "id": "claude-opus-4-20250514",
                    "model": "claude-opus-4-20250514",
                    "displayName": "Claude Opus 4",
                    "description": "Most capable model for complex tasks",
                    "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "",
                    "isDefault": false,
                },
                {
                    "id": "sonnet",
                    "model": "sonnet",
                    "displayName": "Claude Sonnet (Latest)",
                    "description": "Latest Sonnet model",
                    "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "",
                    "isDefault": false,
                },
                {
                    "id": "opus",
                    "model": "opus",
                    "displayName": "Claude Opus (Latest)",
                    "description": "Latest Opus model",
                    "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "",
                    "isDefault": false,
                },
            ]
        }
    }))
}

#[tauri::command]
async fn skills_list(
    _workspace_id: String,
    _state: State<'_, AppState>,
) -> Result<Value, String> {
    // Claude Code doesn't have the same skills concept
    Ok(json!({
        "result": {
            "skills": []
        }
    }))
}

#[tauri::command]
async fn respond_to_server_request(
    _workspace_id: String,
    _request_id: u64,
    _result: Value,
    _state: State<'_, AppState>,
) -> Result<(), String> {
    // Claude Code handles approvals differently - via permission-mode flag
    // This is kept for API compatibility but doesn't do anything
    Ok(())
}

#[tauri::command]
async fn connect_workspace(
    id: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let entry = {
        let workspaces = state.workspaces.lock().await;
        workspaces
            .get(&id)
            .cloned()
            .ok_or("workspace not found")?
    };

    // Load threads for this workspace
    let threads = read_threads(&state.storage_path, &id);

    // Create workspace state
    {
        let mut workspace_states = state.workspace_states.lock().await;
        workspace_states.insert(id.clone(), WorkspaceState {
            entry: entry.clone(),
            threads,
        });
    }

    // Emit connected event
    let _ = app.emit("app-server-event", AppServerEvent {
        workspace_id: id.clone(),
        message: json!({
            "method": "claude/connected",
            "params": { "workspaceId": id }
        }),
    });

    Ok(())
}

#[tauri::command]
async fn get_git_status(
    workspace_id: String,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let workspaces = state.workspaces.lock().await;
    let entry = workspaces
        .get(&workspace_id)
        .ok_or("workspace not found")?
        .clone();

    let repo = Repository::open(&entry.path).map_err(|e| e.to_string())?;

    let branch_name = repo
        .head()
        .ok()
        .and_then(|head| head.shorthand().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown".to_string());

    let mut status_options = StatusOptions::new();
    status_options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true)
        .include_ignored(false);

    let statuses = repo
        .statuses(Some(&mut status_options))
        .map_err(|e| e.to_string())?;

    let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());

    let mut files = Vec::new();
    let mut total_additions = 0i64;
    let mut total_deletions = 0i64;
    for entry in statuses.iter() {
        let path = entry.path().unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let status = entry.status();
        let status_str = if status.contains(Status::WT_NEW) || status.contains(Status::INDEX_NEW) {
            "A"
        } else if status.contains(Status::WT_MODIFIED) || status.contains(Status::INDEX_MODIFIED) {
            "M"
        } else if status.contains(Status::WT_DELETED) || status.contains(Status::INDEX_DELETED) {
            "D"
        } else if status.contains(Status::WT_RENAMED) || status.contains(Status::INDEX_RENAMED) {
            "R"
        } else if status.contains(Status::WT_TYPECHANGE) || status.contains(Status::INDEX_TYPECHANGE) {
            "T"
        } else {
            "--"
        };
        let normalized_path = normalize_git_path(path);
        let include_index = status.intersects(
            Status::INDEX_NEW
                | Status::INDEX_MODIFIED
                | Status::INDEX_DELETED
                | Status::INDEX_RENAMED
                | Status::INDEX_TYPECHANGE,
        );
        let include_workdir = status.intersects(
            Status::WT_NEW
                | Status::WT_MODIFIED
                | Status::WT_DELETED
                | Status::WT_RENAMED
                | Status::WT_TYPECHANGE,
        );
        let (additions, deletions) = diff_stats_for_path(
            &repo,
            head_tree.as_ref(),
            path,
            include_index,
            include_workdir,
        )
        .map_err(|e| e.to_string())?;
        total_additions += additions;
        total_deletions += deletions;
        files.push(GitFileStatus {
            path: normalized_path,
            status: status_str.to_string(),
            additions,
            deletions,
        });
    }

    Ok(json!({
        "branchName": branch_name,
        "files": files,
        "totalAdditions": total_additions,
        "totalDeletions": total_deletions,
    }))
}

#[tauri::command]
async fn get_git_diffs(
    workspace_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<GitFileDiff>, String> {
    let workspaces = state.workspaces.lock().await;
    let entry = workspaces
        .get(&workspace_id)
        .ok_or("workspace not found")?
        .clone();

    let repo = Repository::open(&entry.path).map_err(|e| e.to_string())?;
    let head_tree = repo
        .head()
        .ok()
        .and_then(|head| head.peel_to_tree().ok());

    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);

    let diff = match head_tree.as_ref() {
        Some(tree) => repo
            .diff_tree_to_workdir_with_index(Some(tree), Some(&mut options))
            .map_err(|e| e.to_string())?,
        None => repo
            .diff_tree_to_workdir_with_index(None, Some(&mut options))
            .map_err(|e| e.to_string())?,
    };

    let mut results = Vec::new();
    for (index, delta) in diff.deltas().enumerate() {
        let path = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path());
        let Some(path) = path else {
            continue;
        };
        let patch = match git2::Patch::from_diff(&diff, index) {
            Ok(patch) => patch,
            Err(_) => continue,
        };
        let Some(mut patch) = patch else {
            continue;
        };
        let content = match diff_patch_to_string(&mut patch) {
            Ok(content) => content,
            Err(_) => continue,
        };
        if content.trim().is_empty() {
            continue;
        }
        results.push(GitFileDiff {
            path: normalize_git_path(path.to_string_lossy().as_ref()),
            diff: content,
        });
    }

    Ok(results)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .enable_macos_default_menu(true)
        .setup(|app| {
            let state = AppState::load(&app.handle());
            app.manage(state);
            Ok(())
        })
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            list_workspaces,
            add_workspace,
            remove_workspace,
            start_thread,
            send_user_message,
            start_review,
            respond_to_server_request,
            resume_thread,
            list_threads,
            archive_thread,
            connect_workspace,
            get_git_status,
            get_git_diffs,
            model_list,
            skills_list
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

//! `POST /agent/run` — thClaws-native agent endpoint.
//!
//! Where `/v1/chat/completions` is the OpenAI-compatible surface for
//! external clients (Cursor, Aider, n8n, …), `/agent/run` is the
//! agent-shaped surface for orchestrators that treat thClaws as a
//! sovereign agent peer. It takes an explicit `workspace_dir` and runs
//! the full skill / MCP / plugin / policy bootstrap scoped to that
//! directory — see `dev-plan/25-thclaws-as-agent.md`.
//!
//! Wire shape mirrors `/v1/chat/completions` for the parts that map
//! cleanly (sync JSON, SSE stream, `x_callback` async) but emits
//! native thClaws SSE events instead of OpenAI chunks. That lets
//! orchestrators consume tool calls + skill invocations without
//! pretending they're OpenAI tokens.

use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::convert::Infallible;

use super::callback::{deliver, CallbackPayload, CallbackTarget};
use super::chat::XCallback;
use super::errors::OpenAiError;
use super::AuthOk;
use crate::agent::{collect_agent_turn, AgentEvent, AgentTurnOutcome};
use crate::agent_runtime::{build_runtime_for_workspace, validate_workspace_dir};
use crate::config::AppConfig;

// ── request shape ─────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct AgentRunRequest {
    pub prompt: String,
    /// Absolute path to the per-agent workspace. Read-from for skill /
    /// MCP / policy discovery; read+write for any file tool the agent
    /// invokes. Validated against `THCLAWS_AGENT_WORKSPACE_ROOT` when
    /// set (see [`crate::agent_runtime::validate_workspace_dir`]).
    ///
    /// Optional. When absent or empty, the daemon falls through to its
    /// own current working directory — which is what a single-purpose
    /// pod wants (its own `/workspace`). An orchestrator driving many
    /// workspaces from one daemon supplies it explicitly.
    #[serde(default)]
    pub workspace_dir: Option<String>,
    /// Optional extra system prompt. Appended to the thClaws default
    /// + skill catalog — does NOT replace them.
    #[serde(default)]
    pub system: Option<String>,
    /// Optional model id override. Defaults to whatever the daemon
    /// config carries.
    #[serde(default)]
    pub model: Option<String>,
    /// Session id for multi-turn continuation. When set, the handler
    /// loads the session JSONL from
    /// `<workspace_dir>/.thclaws/state/sessions/<session_id>.jsonl`,
    /// hydrates the agent's history from it, runs the new turn, and
    /// persists the updated history back to the same file. When unset,
    /// a fresh session is created and the new id is returned in the
    /// response (`session_id` JSON field on sync, `session` SSE event
    /// on stream, `session_id` in the 202 ACK on async). Pass the
    /// returned id on the next call to continue the conversation.
    /// Returns 404 (`session_not_found`) if the id is supplied but no
    /// JSONL exists at that path.
    #[serde(default)]
    pub session_id: Option<String>,
    /// job-artifacts: glob patterns naming this run's OUTPUT files
    /// (e.g. `["reports/*.pdf"]`). When the run finishes, matches are
    /// snapshotted + sha256-hashed into the session's artifact store and
    /// served via `GET /v1/sessions/{id}/artifacts[/{aid}]` — a frozen,
    /// Bearer-authenticated, per-job file surface for orchestrators.
    #[serde(default)]
    pub collect_files: Option<Vec<String>>,
    /// `true` (default) → SSE stream of native agent events.
    /// `false` → wait for completion, return one JSON result.
    /// Ignored when `x_callback` is present (async always 202s).
    #[serde(default = "default_stream")]
    pub stream: bool,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Fire-and-forget mode. Same envelope as
    /// `chat_completions::XCallback` — handler returns 202 ACK
    /// immediately and POSTs the terminal payload to the callback URL
    /// when the run finishes.
    #[serde(default)]
    pub x_callback: Option<XCallback>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HistoryPersistence {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

impl HistoryPersistence {
    fn unconfirmed(error: &'static str) -> Self {
        Self {
            status: "unconfirmed",
            error: Some(error),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentSessionReceipt {
    pub session_id: String,
    pub turn_id: String,
    pub history_persistence: HistoryPersistence,
}

#[derive(Debug)]
struct ResolvedSession {
    session: crate::session::Session,
    store: crate::session::SessionStore,
    lease: crate::session::SessionTurnLease,
    turn_id: String,
}

impl ResolvedSession {
    fn receipt(&self, history_persistence: HistoryPersistence) -> AgentSessionReceipt {
        AgentSessionReceipt {
            session_id: self.session.id.clone(),
            turn_id: self.turn_id.clone(),
            history_persistence,
        }
    }
}

fn default_stream() -> bool {
    true
}

// ── handler ───────────────────────────────────────────────────────────

pub async fn agent_run(
    _auth: AuthOk,
    Json(req): Json<AgentRunRequest>,
) -> Result<Response, Response> {
    // Resolve workspace_dir up-front so all paths (sync/SSE/async)
    // share the same 400 surface.
    //
    // dev-plan/26 Phase B: when the caller omits workspace_dir (or
    // sends an empty string), fall through to the daemon's CWD. For
    // a freelancer-mode pod that's typically `/workspace`. The
    // existing `THCLAWS_AGENT_WORKSPACE_ROOT` gate doesn't apply to
    // the CWD fallback — operators control the daemon's CWD at
    // launch time, which IS the safety boundary.
    let workspace_dir = match req
        .workspace_dir
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => validate_workspace_dir(raw).map_err(|msg| {
            (
                StatusCode::BAD_REQUEST,
                Json(OpenAiError::invalid_request(msg, "invalid_workspace_dir")),
            )
                .into_response()
        })?,
        None => std::env::current_dir().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OpenAiError::server_error(format!(
                    "could not resolve daemon CWD as default workspace_dir: {e}"
                ))),
            )
                .into_response()
        })?,
    };

    if let Some(callback) = req.x_callback.clone() {
        return agent_run_async(req, workspace_dir, callback).await;
    }

    if req.stream {
        return agent_run_stream(req, workspace_dir).await;
    }

    agent_run_sync(req, workspace_dir).await
}

// ── sync (non-stream) path ────────────────────────────────────────────

async fn agent_run_sync(
    req: AgentRunRequest,
    workspace_dir: std::path::PathBuf,
) -> Result<Response, Response> {
    let model = effective_config(&req).model;
    let resolved = resolve_session(&workspace_dir, req.session_id.as_deref(), &model)
        .map_err(|response| *response)?;
    let (outcome, receipt) = run_outcome_with_session(&req, &workspace_dir, resolved)
        .await
        .map_err(|e| {
            let msg = format!("{e}");
            eprintln!("[api_v1] agent_run sync failure: {msg}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OpenAiError::server_error(msg)),
            )
                .into_response()
        })?;
    let usage = outcome.usage.unwrap_or_default();
    Ok(Json(json!({
        "model": model,
        "workspace_dir": workspace_dir.display().to_string(),
        "session_id": receipt.session_id,
        "turn_id": receipt.turn_id,
        "history_persistence": receipt.history_persistence,
        "summary": outcome.text,
        "stop_reason": outcome.stop_reason,
        "iterations": outcome.iterations,
        "usage": {
            "prompt_tokens": usage.input_tokens,
            "completion_tokens": usage.output_tokens,
            "cached_input_tokens": usage.cache_read_input_tokens,
            "cache_creation_input_tokens": usage.cache_creation_input_tokens,
            "reasoning_output_tokens": usage.reasoning_output_tokens,
        },
    }))
    .into_response())
}

// ── SSE stream path ───────────────────────────────────────────────────

async fn agent_run_stream(
    req: AgentRunRequest,
    workspace_dir: std::path::PathBuf,
) -> Result<Response, Response> {
    let config = effective_config(&req);
    let ResolvedSession {
        session,
        store,
        lease,
        turn_id,
    } = resolve_session(&workspace_dir, req.session_id.as_deref(), &config.model)
        .map_err(|response| *response)?;
    let session_id_for_event = session.id.clone();
    let runtime = build_runtime_for_workspace(&config, &workspace_dir, req.system.as_deref())
        .await
        .map_err(|e| {
            let msg = format!("{e}");
            eprintln!("[api_v1] agent_run stream setup failure: {msg}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OpenAiError::server_error(msg)),
            )
                .into_response()
        })?;
    runtime.agent.set_history(session.messages.clone());

    let model_for_stream = config.model.clone();
    let collect_patterns = req.collect_files.clone();
    let ws_for_snapshot = workspace_dir.clone();
    let prompt = req.prompt;
    let stream = async_stream::stream! {
        // Keep the runtime alive (MCP subprocesses, skill store handle)
        // until the stream finishes. Move it into the generator body
        // so its Drop happens after the last yield.
        let runtime = runtime;
        let mut session = session;
        let store = store;
        let lease = lease;

        // Surface the session id up-front so the client knows which id
        // to pass on the next call (continuation or fresh-id echo).
        yield Ok::<_, Infallible>(named_event(
            "session",
            json!({ "id": session_id_for_event, "turn_id": turn_id }),
        ));

        let mut turn = Box::pin(runtime.agent.run_turn(prompt));
        let mut emitted_error = false;
        while let Some(ev) = turn.next().await {
            match ev {
                Ok(AgentEvent::Text(s)) => {
                    if !s.is_empty() {
                        yield Ok::<_, Infallible>(named_event("text", json!({ "delta": s })));
                    }
                }
                Ok(AgentEvent::Thinking(s)) => {
                    if !s.is_empty() {
                        yield Ok(named_event("thinking", json!({ "delta": s })));
                    }
                }
                Ok(AgentEvent::ToolCallStart { id, name, input }) => {
                    // Skill invocations are tool calls under the hood
                    // (the `Skill` tool); surface them as a distinct
                    // event so consumers don't have to special-case
                    // the tool name on every parse.
                    let event_name = if name == "Skill" { "skill_invoked" } else { "tool_use_start" };
                    yield Ok(named_event(event_name, json!({
                        "id": id,
                        "name": name,
                        "input": input,
                    })));
                }
                Ok(AgentEvent::ToolCallResult { id, name, output, .. }) => {
                    let (status, payload) = match output {
                        Ok(s) => ("ok", s),
                        Err(s) => ("error", s),
                    };
                    let event_name = if name == "Skill" { "skill_invoked_result" } else { "tool_use_result" };
                    yield Ok(named_event(event_name, json!({
                        "id": id,
                        "name": name,
                        "status": status,
                        "output": payload,
                    })));
                }
                Ok(AgentEvent::ToolCallDenied { id, name }) => {
                    yield Ok(named_event("tool_use_denied", json!({
                        "id": id,
                        "name": name,
                    })));
                }
                Ok(AgentEvent::IterationStart { .. }) => {}
                Ok(AgentEvent::Progress(_)) => {}
                Ok(AgentEvent::UserMessageInjected { text }) => {
                    yield Ok(named_event("user_message_injected", json!({ "text": text })));
                }
                Ok(AgentEvent::Done { stop_reason, usage }) => {
                    yield Ok(named_event("usage", json!({
                        "prompt_tokens": usage.input_tokens,
                        "completion_tokens": usage.output_tokens,
                        "cached_input_tokens": usage.cache_read_input_tokens,
                        "cache_creation_input_tokens": usage.cache_creation_input_tokens,
                        "reasoning_output_tokens": usage.reasoning_output_tokens,
                    })));
                    yield Ok(named_event("result", json!({
                        "model": model_for_stream,
                        "stop_reason": stop_reason,
                    })));
                }
                Err(e) => {
                    emitted_error = true;
                    yield Ok(named_event("error", json!({
                        "message": format!("{e}"),
                    })));
                    break;
                }
            }
        }

        session.sync(runtime.agent.history_snapshot());
        let history_persistence = persist_history(&store, &mut session, &turn_id);
        snapshot_collect_files(collect_patterns.as_deref(), &ws_for_snapshot, &session.id);
        drop(lease);
        yield Ok(named_event("history_persistence", json!(AgentSessionReceipt {
            session_id: session.id.clone(), turn_id, history_persistence,
        })));

        if !emitted_error {
            // Terminal sentinel — clients can use this as an unambiguous
            // end-of-stream marker instead of waiting for connection close.
            yield Ok(Event::default().data("[DONE]"));
        }
    };

    let sse = Sse::new(stream).keep_alive(KeepAlive::new());
    Ok(sse.into_response())
}

// ── async (x_callback) path ───────────────────────────────────────────

async fn agent_run_async(
    req: AgentRunRequest,
    workspace_dir: std::path::PathBuf,
    callback: XCallback,
) -> Result<Response, Response> {
    let target = CallbackTarget::from_request(&callback).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(OpenAiError::invalid_request(e, "invalid_x_callback")),
        )
            .into_response()
    })?;

    // Resolve the session BEFORE the 202 so the ACK can include the
    // id. The task below takes ownership; we keep a clone of the id
    // for the response. 404 surfaces here on a stale session id rather
    // than disappearing into the callback path.
    let effective_model = effective_config(&req).model;
    let resolved = resolve_session(&workspace_dir, req.session_id.as_deref(), &effective_model)
        .map_err(|response| *response)?;
    let session_id_for_ack = resolved.session.id.clone();
    let turn_id_for_ack = resolved.turn_id.clone();
    let failed_receipt = resolved.receipt(HistoryPersistence::unconfirmed("turn_failed"));
    let panic_receipt = failed_receipt.clone();

    let run_id = target.run_id.clone();
    let model = req.model.clone().unwrap_or_default();
    let started_at = chrono::Utc::now();

    let target_for_task = target.clone();
    let model_for_task = model.clone();
    let run_id_for_task = run_id.clone();
    let workspace_for_task = workspace_dir.clone();
    let req_for_task = req;
    let handle = tokio::spawn(async move {
        let (outcome, receipt) =
            match run_outcome_with_session(&req_for_task, &workspace_for_task, resolved).await {
                Ok((outcome, receipt)) => (Ok(outcome), receipt),
                Err(error) => (Err(error), failed_receipt),
            };
        let mut payload =
            CallbackPayload::from_outcome(&run_id_for_task, &model_for_task, started_at, outcome);
        payload.agent_session = Some(receipt);
        deliver(&target_for_task, &payload).await;
    });

    let watch_run_id = run_id.clone();
    let watch_target = target.clone();
    tokio::spawn(async move {
        match handle.await {
            Ok(()) => {}
            Err(join_err) if join_err.is_panic() => {
                eprintln!(
                    "[api_v1] agent_run async callback_failed run_id={} reason=task_panicked",
                    watch_run_id
                );
                let mut payload = CallbackPayload::panic_payload(&watch_run_id, started_at);
                payload.agent_session = Some(panic_receipt);
                deliver(&watch_target, &payload).await;
            }
            Err(join_err) => {
                eprintln!(
                    "[api_v1] agent_run async callback_failed run_id={} reason=task_cancelled error=\"{join_err}\"",
                    watch_run_id
                );
            }
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "run_id": run_id,
            "session_id": session_id_for_ack,
            "turn_id": turn_id_for_ack,
            "status": "accepted",
            "model": model,
            "workspace_dir": workspace_dir.display().to_string(),
        })),
    )
        .into_response())
}

// ── shared internals ──────────────────────────────────────────────────

/// Resolve the session for this turn — either load an existing one
/// (when `session_id` is supplied) or mint a new one. Sessions live at
/// `<workspace_dir>/.thclaws/state/sessions/<id>.jsonl` (project-scoped so a
/// pod / employee instance keeps its conversation history alongside
/// the workspace it serves). 404 when an id is supplied but no file
/// exists — never silently creates a new session under the caller's
/// id, since that would mask a typo as "agent forgot everything."
fn resolve_session(
    workspace_dir: &std::path::Path,
    session_id: Option<&str>,
    model: &str,
) -> Result<ResolvedSession, Box<Response>> {
    let store = crate::session::SessionStore::new(workspace_dir.join(".thclaws/state/sessions"));
    let requested = session_id.map(str::trim).filter(|s| !s.is_empty());
    let fresh =
        crate::session::Session::new(model.to_string(), workspace_dir.display().to_string());
    let id = requested.unwrap_or(&fresh.id);
    crate::session::SessionStore::validate_id(id).map_err(|error| -> Box<Response> {
        (
            StatusCode::BAD_REQUEST,
            Json(OpenAiError::invalid_request(
                error.to_string(),
                "invalid_session_id",
            )),
        )
            .into_response()
            .into()
    })?;
    let lease = store
        .try_turn_lease(id)
        .map_err(|error| -> Box<Response> {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OpenAiError::server_error(format!(
                    "could not reserve session: {error}"
                ))),
            )
                .into_response()
                .into()
        })?
        .ok_or_else(|| -> Box<Response> {
            (
                StatusCode::CONFLICT,
                Json(OpenAiError::invalid_request(
                    "session already has an active turn",
                    "session_busy",
                )),
            )
                .into_response()
                .into()
        })?;
    // Read only after reserving: append safety alone cannot prevent stale-context turns.
    let session = if let Some(id) = requested {
        store.load(id).map_err(|error| -> Box<Response> {
            (
                StatusCode::NOT_FOUND,
                Json(OpenAiError::invalid_request(
                    format!("session '{id}' not found in workspace: {error}"),
                    "session_not_found",
                )),
            )
                .into_response()
                .into()
        })?
    } else {
        fresh
    };
    if !lease.covers(&store, &session.id).unwrap_or(false) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(OpenAiError::invalid_request(
                "session header does not match the reserved session",
                "session_identity_mismatch",
            )),
        )
            .into_response()
            .into());
    }
    Ok(ResolvedSession {
        session,
        store,
        lease,
        turn_id: format!("turn-{}", uuid::Uuid::new_v4()),
    })
}

fn persist_history(
    store: &crate::session::SessionStore,
    session: &mut crate::session::Session,
    turn_id: &str,
) -> HistoryPersistence {
    match store.save(session) {
        Ok(_) => HistoryPersistence {
            status: "saved",
            error: None,
        },
        Err(error) => {
            eprintln!(
                "[api_v1] session save unconfirmed session_id={} turn_id={turn_id}: {error}",
                session.id
            );
            HistoryPersistence::unconfirmed("history_save_failed")
        }
    }
}

/// One turn against an already-resolved session. Sets the session's
/// history onto the agent, runs the turn, then syncs new messages back
/// onto the session and attempts to save while still owning the lease.
/// Execution and history persistence are independent facts: a save error
/// never replays a turn whose tools may already have had effects.
async fn run_outcome_with_session(
    req: &AgentRunRequest,
    workspace_dir: &std::path::Path,
    resolved: ResolvedSession,
) -> crate::error::Result<(AgentTurnOutcome, AgentSessionReceipt)> {
    let ResolvedSession {
        mut session,
        store,
        lease: _lease,
        turn_id,
    } = resolved;
    let config = effective_config(req);
    let runtime =
        build_runtime_for_workspace(&config, workspace_dir, req.system.as_deref()).await?;
    runtime.agent.set_history(session.messages.clone());
    let turn = runtime.agent.run_turn(req.prompt.clone());
    let outcome = collect_agent_turn(turn).await?;
    session.sync(runtime.agent.history_snapshot());
    let history_persistence = persist_history(&store, &mut session, &turn_id);
    snapshot_collect_files(req.collect_files.as_deref(), workspace_dir, &session.id);
    Ok((
        outcome,
        AgentSessionReceipt {
            session_id: session.id,
            turn_id,
            history_persistence,
        },
    ))
}

/// job-artifacts: freeze the run's declared outputs at completion. Never
/// fatal — a snapshot failure is logged and the run result still returns.
fn snapshot_collect_files(
    patterns: Option<&[String]>,
    workspace_dir: &std::path::Path,
    session_id: &str,
) {
    // No patterns ⇒ nothing was requested, so nothing is written. The GET
    // then 404s with `snapshot_not_requested`, which is how a caller tells
    // "never asked" from "asked and it broke" (#191).
    let Some(patterns) = patterns.filter(|p| !p.is_empty()) else {
        return;
    };
    match super::artifacts::snapshot_artifacts(workspace_dir, session_id, patterns) {
        Ok(m) => eprintln!(
            "[api_v1] artifacts: snapshotted {} file(s) for {} ({} skipped)",
            m.artifacts.len(),
            session_id,
            m.skipped.len()
        ),
        Err(e) => {
            // Still non-fatal to the run, but no longer stderr-only: persist
            // a `failed` manifest so the orchestrator that dispatched this
            // job can see the outcome over HTTP.
            eprintln!("[api_v1] artifacts snapshot failed for {session_id}: {e}");
            if let Err(e2) = super::artifacts::record_snapshot_failure(
                workspace_dir,
                session_id,
                patterns,
                &e.to_string(),
            ) {
                eprintln!("[api_v1] artifacts: couldn't record the failure for {session_id}: {e2}");
            }
        }
    }
}

fn effective_config(req: &AgentRunRequest) -> AppConfig {
    let mut config = AppConfig::load().unwrap_or_default();
    if let Some(m) = req.model.as_ref().filter(|s| !s.trim().is_empty()) {
        config.model = m.clone();
    }
    if let Some(max) = req.max_tokens {
        config.max_tokens = max;
    }
    let _ = req.temperature; // reserved; not all providers honor it
    config
}

fn named_event(name: &str, payload: serde_json::Value) -> Event {
    Event::default().event(name).data(payload.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_minimal_request() {
        let raw = serde_json::json!({
            "prompt": "hello",
            "workspace_dir": "/tmp/agent-1",
        });
        let req: AgentRunRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.prompt, "hello");
        assert_eq!(req.workspace_dir.as_deref(), Some("/tmp/agent-1"));
        assert!(req.stream); // default
        assert!(req.system.is_none());
        assert!(req.x_callback.is_none());
    }

    #[test]
    fn deserialize_freelancer_request_without_workspace_dir() {
        // dev-plan/26 Phase B: pods omit workspace_dir entirely and
        // the handler falls back to the daemon's CWD.
        let raw = serde_json::json!({
            "prompt": "hello",
        });
        let req: AgentRunRequest = serde_json::from_value(raw).unwrap();
        assert!(
            req.workspace_dir.is_none(),
            "missing workspace_dir should deserialize as None, not Some(\"\")"
        );
    }

    #[test]
    fn deserialize_workspace_dir_empty_string_accepted() {
        // Empty-string is treated identically to absent by the handler
        // (both fall through to CWD). Make sure deserialization itself
        // doesn't reject the empty value.
        let raw = serde_json::json!({
            "prompt": "hello",
            "workspace_dir": "",
        });
        let req: AgentRunRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.workspace_dir.as_deref(), Some(""));
    }

    #[test]
    fn deserialize_full_request_with_xcallback() {
        let raw = serde_json::json!({
            "prompt": "do work",
            "workspace_dir": "/tmp/agent-1",
            "system": "You are helpful.",
            "model": "claude-sonnet-4-6",
            "session_id": "sess-1",
            "stream": false,
            "temperature": 0.3,
            "max_tokens": 8192,
            "x_callback": {
                "url": "https://receiver.example/cb",
                "api_key": "secret",
                "run_id": "run-1"
            }
        });
        let req: AgentRunRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.model.as_deref(), Some("claude-sonnet-4-6"));
        assert!(!req.stream);
        assert_eq!(req.temperature, Some(0.3));
        let cb = req.x_callback.expect("x_callback");
        assert_eq!(cb.run_id, "run-1");
    }

    #[test]
    fn unknown_fields_silently_ignored() {
        // Matches OpenAI tolerance — forward-compat space for
        // mcp_overrides, policy_overrides, etc.
        let raw = serde_json::json!({
            "prompt": "x",
            "workspace_dir": "/tmp/a",
            "mcp_overrides": [{"name": "fs"}],
            "future_field": 42,
        });
        let req: AgentRunRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.prompt, "x");
    }

    #[tokio::test]
    async fn rejects_relative_workspace_dir_with_400() {
        // When workspace_dir is explicitly supplied, it must be absolute.
        // (The freelancer fallback to daemon CWD only kicks in when the
        // field is absent or empty — not when it's set to an invalid value.)
        let supplied = "relative/path";
        let err = crate::agent_runtime::validate_workspace_dir(supplied).unwrap_err();
        assert!(err.contains("must be absolute"), "got: {err}");
    }

    #[test]
    fn resolve_session_mints_new_when_id_absent() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_session(dir.path(), None, "claude-sonnet-4-6")
            .expect("fresh session creation should succeed");
        assert!(resolved.session.id.starts_with("sess-"));
        assert_eq!(resolved.session.model, "claude-sonnet-4-6");
        assert!(resolved.session.messages.is_empty());
    }

    #[test]
    fn resolve_session_loads_existing_jsonl() {
        // Seed a session JSONL on disk under <workspace>/.thclaws/sessions/
        // then resolve with that id — should return the persisted session,
        // not mint a fresh one.
        let dir = tempfile::tempdir().unwrap();
        let store_root = dir.path().join(".thclaws").join("state").join("sessions");
        std::fs::create_dir_all(&store_root).unwrap();
        let store = crate::session::SessionStore::new(store_root);
        let mut seed =
            crate::session::Session::new("claude-sonnet-4-6", dir.path().display().to_string());
        let seed_id = seed.id.clone();
        store.save(&mut seed).unwrap();

        let resolved = resolve_session(dir.path(), Some(&seed_id), "claude-sonnet-4-6")
            .expect("existing session should load");
        assert_eq!(resolved.session.id, seed_id);
    }

    #[tokio::test]
    async fn resolve_session_returns_404_for_unknown_id() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_session(dir.path(), Some("sess-does-not-exist"), "gpt-4o")
            .expect_err("unknown id should not silently create a fresh session");
        // Map back through axum's Response — we only need to verify the
        // status; OpenAiError shape is covered by the chat tests.
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    fn seed_session(workspace: &std::path::Path) -> String {
        let store = crate::session::SessionStore::new(workspace.join(".thclaws/state/sessions"));
        let mut seed = crate::session::Session::new("oai/test", workspace.display().to_string());
        seed.messages
            .push(crate::types::Message::user("initial history"));
        store.save(&mut seed).unwrap();
        seed.id
    }

    #[test]
    fn resolve_reserves_before_load_and_next_turn_reads_latest_history() {
        let dir = tempfile::tempdir().unwrap();
        let id = seed_session(dir.path());
        let mut first = resolve_session(dir.path(), Some(&id), "oai/test").unwrap();
        assert_eq!(first.session.messages.len(), 1);
        assert_eq!(
            resolve_session(dir.path(), Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        first
            .session
            .messages
            .push(crate::types::Message::assistant("first completed"));
        assert_eq!(
            persist_history(&first.store, &mut first.session, &first.turn_id).status,
            "saved"
        );
        // Even after writing, no second execution begins until the owner exits.
        assert_eq!(
            resolve_session(dir.path(), Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        let first_id = first.turn_id.clone();
        drop(first);
        let next = resolve_session(dir.path(), Some(&id), "oai/test").unwrap();
        assert_eq!(next.session.messages.len(), 2);
        assert_ne!(first_id, next.turn_id);
    }

    #[test]
    fn resolve_rejects_header_redirect_and_releases_its_lease() {
        let dir = tempfile::tempdir().unwrap();
        let id = seed_session(dir.path());
        let root = dir.path().join(".thclaws/state/sessions");
        std::fs::copy(root.join(format!("{id}.jsonl")), root.join("other.jsonl")).unwrap();
        assert_eq!(
            resolve_session(dir.path(), Some("other"), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let store = crate::session::SessionStore::new(root);
        assert!(store.try_turn_lease("other").unwrap().is_some());
    }

    struct TestEnvironment {
        _guard: std::sync::MutexGuard<'static, ()>,
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
        home: tempfile::TempDir,
    }

    impl TestEnvironment {
        fn new(base: &str) -> Self {
            let guard = crate::kms::test_env_lock();
            let home = tempfile::tempdir().unwrap();
            let config = home.path().join("config.json");
            std::fs::write(&config, serde_json::to_vec(&AppConfig::default()).unwrap()).unwrap();
            let replacements = [
                ("HOME", home.path().to_string_lossy().to_string()),
                ("THCLAWS_CONFIG", config.to_string_lossy().to_string()),
                ("THCLAWS_DISABLE_KEYCHAIN", "1".into()),
                ("OPENAI_COMPAT_BASE_URL", base.into()),
                ("OPENAI_COMPAT_API_KEY", "fixture-only".into()),
                (
                    "THCLAWS_AGENT_WORKSPACE_ROOT",
                    home.path().to_string_lossy().to_string(),
                ),
            ];
            let vars = replacements
                .iter()
                .map(|(key, _)| (*key, std::env::var_os(key)))
                .collect();
            for (key, value) in replacements {
                std::env::set_var(key, value);
            }
            Self {
                _guard: guard,
                vars,
                home,
            }
        }
        fn workspace(&self) -> std::path::PathBuf {
            let path = self.home.path().join("workspace");
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for TestEnvironment {
        fn drop(&mut self) {
            for (key, value) in &self.vars {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(key);
                }
            }
        }
    }

    #[derive(Clone)]
    struct Completion {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_path: Option<std::path::PathBuf>,
        delay: std::time::Duration,
    }

    impl wiremock::Respond for Completion {
        fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(path) = &self.fail_path {
                // The provider has been reached, so execution/history hydration happened.
                // A directory at the actual JSONL path makes the subsequent real write fail.
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            wiremock::ResponseTemplate::new(200)
                .set_delay(self.delay)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(format!("data: {}\n\ndata: [DONE]\n\n", json!({
                    "id":"fixture", "object":"chat.completion.chunk", "model":"test",
                    "choices":[{"index":0,"delta":{"role":"assistant","content":"completed"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                })))
        }
    }

    fn request(workspace: &std::path::Path, id: &str, stream: bool) -> AgentRunRequest {
        serde_json::from_value(json!({"prompt":"do one bounded turn","workspace_dir":workspace,"model":"oai/test","session_id":id,"stream":stream})).unwrap()
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn wait_for_calls(calls: &std::sync::atomic::AtomicUsize) {
        for _ in 0..200 {
            if calls.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("loopback provider was never called");
    }

    #[tokio::test]
    async fn all_agent_modes_reject_concurrent_session_before_a_second_provider_call() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer,
        };
        let provider = MockServer::start().await;
        let env = TestEnvironment::new(&provider.uri());
        let workspace = env.workspace();
        let id = seed_session(&workspace);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(Completion {
                calls: calls.clone(),
                fail_path: None,
                delay: std::time::Duration::from_secs(1),
            })
            .mount(&provider)
            .await;
        let first_req = request(&workspace, &id, false);
        let first = tokio::spawn(agent_run(AuthOk, Json(first_req)));
        wait_for_calls(&calls).await;
        for mode in ["sync", "sse", "callback"] {
            let mut req = request(&workspace, &id, mode == "sse");
            if mode == "callback" {
                req.x_callback=Some(serde_json::from_value(json!({"url":format!("{}/callback",provider.uri()),"api_key":"fixture","run_id":"one"})).unwrap());
            }
            let error = agent_run(AuthOk, Json(req)).await.unwrap_err();
            assert_eq!(error.status(), StatusCode::CONFLICT);
            assert_eq!(response_json(error).await["error"]["code"], "session_busy");
        }
        let response = first.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        assert_eq!(value["history_persistence"]["status"], "saved");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let resolved = resolve_session(&workspace, Some(&id), "oai/test").unwrap();
        assert!(resolved.session.messages.len() >= 3);
    }

    #[tokio::test]
    async fn executed_turns_disclose_real_history_write_failure_without_replay() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer,
        };
        for mode in ["sync", "sse", "callback"] {
            let provider = MockServer::start().await;
            let env = TestEnvironment::new(&provider.uri());
            let workspace = env.workspace();
            let id = seed_session(&workspace);
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let jsonl = workspace
                .join(".thclaws/state/sessions")
                .join(format!("{id}.jsonl"));
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(Completion {
                    calls: calls.clone(),
                    fail_path: Some(jsonl),
                    delay: std::time::Duration::ZERO,
                })
                .mount(&provider)
                .await;
            Mock::given(path("/callback"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .mount(&provider)
                .await;
            let mut req = request(&workspace, &id, mode == "sse");
            if mode == "callback" {
                req.x_callback=Some(serde_json::from_value(json!({"url":format!("{}/callback",provider.uri()),"api_key":"fixture","run_id":"one"})).unwrap());
            }
            let response = agent_run(AuthOk, Json(req)).await.unwrap();
            let receipt = if mode == "sse" {
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                assert!(text.contains("completed"));
                assert!(
                    text.find("event: result").unwrap()
                        < text.find("event: history_persistence").unwrap()
                );
                assert!(
                    text.find("event: history_persistence").unwrap()
                        < text.find("data: [DONE]").unwrap()
                );
                let block = text.split("event: history_persistence\n").nth(1).unwrap();
                serde_json::from_str::<serde_json::Value>(
                    block
                        .lines()
                        .find_map(|line| line.strip_prefix("data: "))
                        .unwrap(),
                )
                .unwrap()
            } else if mode == "callback" {
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                let ack = response_json(response).await;
                let mut callback = None;
                for _ in 0..200 {
                    callback = provider
                        .received_requests()
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|r| r.url.path() == "/callback");
                    if callback.is_some() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let value: serde_json::Value =
                    serde_json::from_slice(&callback.unwrap().body).unwrap();
                assert_eq!(value["status"], "succeeded");
                assert_eq!(value["summary"], "completed");
                assert_eq!(value["turn_id"], ack["turn_id"]);
                value
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                let value = response_json(response).await;
                assert_eq!(value["summary"], "completed");
                value
            };
            assert_eq!(receipt["session_id"], id);
            assert!(receipt["turn_id"].as_str().unwrap().starts_with("turn-"));
            assert_eq!(receipt["history_persistence"]["status"], "unconfirmed");
            assert_eq!(
                receipt["history_persistence"]["error"],
                "history_save_failed"
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let store =
                crate::session::SessionStore::new(workspace.join(".thclaws/state/sessions"));
            assert!(store.try_turn_lease(&id).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn dropping_unconsumed_sse_releases_lease_without_executing_provider() {
        let provider = wiremock::MockServer::start().await;
        let env = TestEnvironment::new(&provider.uri());
        let workspace = env.workspace();
        let id = seed_session(&workspace);
        let response = agent_run(AuthOk, Json(request(&workspace, &id, true)))
            .await
            .unwrap();
        assert_eq!(
            resolve_session(&workspace, Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        drop(response);
        assert!(resolve_session(&workspace, Some(&id), "oai/test").is_ok());
        assert!(provider.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_active_sse_releases_lease_without_replaying_the_turn() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer,
        };
        let provider = MockServer::start().await;
        let env = TestEnvironment::new(&provider.uri());
        let workspace = env.workspace();
        let id = seed_session(&workspace);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(Completion {
                calls: calls.clone(),
                fail_path: None,
                delay: std::time::Duration::from_secs(10),
            })
            .mount(&provider)
            .await;
        let response = agent_run(AuthOk, Json(request(&workspace, &id, true)))
            .await
            .unwrap();
        let reader =
            tokio::spawn(
                async move { axum::body::to_bytes(response.into_body(), 1024 * 1024).await },
            );
        wait_for_calls(&calls).await;
        assert_eq!(
            resolve_session(&workspace, Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        reader.abort();
        assert!(reader.await.unwrap_err().is_cancelled());
        let next = resolve_session(&workspace, Some(&id), "oai/test").unwrap();
        assert_eq!(next.session.messages.len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn fresh_session_is_reserved_before_it_has_a_history_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = resolve_session(dir.path(), None, "oai/test").unwrap();
        assert!(!first.store.path_for(&first.session.id).exists());
        let id = first.session.id.clone();
        assert_eq!(
            resolve_session(dir.path(), Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::CONFLICT
        );
        drop(first);
        assert_eq!(
            resolve_session(dir.path(), Some(&id), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve_session(dir.path(), Some("../outside"), "oai/test")
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}

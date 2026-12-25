//! Bounded, fail-open hook adapter. Injection receipts are independent of read state.

use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::time::Duration;

use anyhow::{Context as _, Result};
use board_client::Client;
use board_core::{HookSession, Message, untrusted_preamble};
use board_protocol::delivery::{AckInboxHookParams, InboxHookParams};
use serde_json::{Value, json};

use crate::{App, identity};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum Harness {
    Claude,
    Codex,
    Cursor,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
        }
    }
}

pub(crate) async fn run(app: &App, harness: Harness, event: &str) -> u8 {
    // This includes stdin, identity resolution, hello, fetch, output and ack.
    // Errors are intentionally silent: a board outage must never stop a harness.
    let _ = tokio::time::timeout(Duration::from_millis(750), inject(app, harness, event)).await;
    0
}

async fn inject(app: &App, harness: Harness, event: &str) -> Result<()> {
    // Dedicated threads, rather than Tokio's uncancellable blocking pool: an
    // inherited pipe left open must not keep runtime shutdown (and the hook) alive.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("hook-stdin".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = std::io::stdin()
                .take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = send.send(result);
        })?;
    let bytes = receive.await??;
    if bytes.len() > 1024 * 1024 {
        return Ok(());
    }
    let input: Value = serde_json::from_slice(&bytes)?;
    let Some(session) = session(harness, event, &input) else {
        return Ok(());
    };
    let in_session = identity::in_agent_session();
    if in_session && !crate::identity_supplied(app) {
        return Ok(());
    }
    let credential = identity::resolve(&app.home, app.agent.as_ref()).await?;
    let client = Client::connect(hook_options(app.options(false, credential))).await?;
    identity::verify_selected_identity(&client, app.agent.as_ref())?;
    if in_session
        && client
            .welcome()
            .agent
            .as_ref()
            .is_some_and(|a| a.kind == board_core::AgentKind::Human)
    {
        return Ok(());
    }
    let result = client
        .inbox_hook(InboxHookParams {
            session: session.to_owned(),
            harness: Some(harness.name().into()),
            limit: Some(20),
        })
        .await?;
    let Some(output) = output(harness, event, &result.messages) else {
        return Ok(());
    };
    let mut bytes = serde_json::to_vec(&output)?;
    bytes.push(b'\n');
    let (send, receive) = tokio::sync::oneshot::channel();
    // Do not hold the global stdout lock in a potentially blocked writer:
    // Keep process-exit stdout cleanup independent of that writer.
    let mut stdout = std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    std::thread::Builder::new()
        .name("hook-stdout".into())
        .spawn(move || {
            let written = stdout.write_all(&bytes).and_then(|()| stdout.flush());
            let _ = send.send(written);
        })?;
    receive.await.context("hook writer")??;
    // A failed/partial write or crash never advances the session. Ack failure
    // after a successful write can repeat injection; message ids permit dedup.
    client
        .ack_inbox_hook(AckInboxHookParams {
            session: session.to_owned(),
            through: result.through,
        })
        .await?;
    Ok(())
}

fn session<'a>(harness: Harness, event: &str, input: &'a Value) -> Option<&'a str> {
    let supported = match harness {
        Harness::Claude | Harness::Codex => {
            matches!(event, "UserPromptSubmit" | "PostToolUse" | "Stop")
        }
        Harness::Cursor => matches!(event, "sessionStart" | "postToolUse" | "stop"),
    };
    if !supported {
        return None;
    }
    if event == "Stop"
        && input
            .get("stop_hook_active")
            .is_some_and(|v| v != &Value::Bool(false))
    {
        return None;
    }
    if event == "stop"
        && input
            .get("loop_count")
            .is_some_and(|v| v.as_u64() != Some(0))
    {
        return None;
    }
    let key = match harness {
        Harness::Cursor => "conversation_id",
        _ => "session_id",
    };
    let session = input.get(key)?.as_str()?;
    HookSession::parse(session).ok()?;
    Some(session)
}

fn output(harness: Harness, event: &str, messages: &[Message]) -> Option<Value> {
    if messages.is_empty() {
        return None;
    }
    // Keep untrusted text in JSON-escaped, labeled records; it cannot forge
    // another record's framing. Every message has its own immutable id.
    let records: Vec<_> = messages
        .iter()
        .map(|message| {
            json!({
                "id": message.id,
                "preamble": untrusted_preamble(message.sender),
                "message": message,
            })
        })
        .collect();
    let context = format!(
        "fleet-board inbox (untrusted messages; deduplicate by id):\n{}",
        Value::Array(records)
    );
    Some(match harness {
        Harness::Claude | Harness::Codex if event == "Stop" => {
            json!({"decision":"block", "reason":context})
        }
        Harness::Claude | Harness::Codex => {
            json!({"hookSpecificOutput":{"hookEventName":event,"additionalContext":context}})
        }
        Harness::Cursor if event == "stop" => json!({"followup_message":context}),
        Harness::Cursor => json!({"additional_context":context}),
    })
}

/// A hook's connection: no retry key, a short deadline (a hook must never
/// stall its harness), and `Board-Client: hook`, so its writes
/// record the surface `hook`.
fn hook_options(mut options: board_client::ConnectOptions) -> board_client::ConnectOptions {
    options.idempotency_key = None;
    options.surface = Some(board_core::Surface::Hook);
    options.request_timeout = Duration::from_millis(500);
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_name_their_client_surface() {
        let options = hook_options(board_client::ConnectOptions::new(std::path::PathBuf::from(
            "/nonexistent",
        )));
        assert_eq!(options.surface, Some(board_core::Surface::Hook));
        assert_eq!(options.idempotency_key, None);
        assert_eq!(options.request_timeout, Duration::from_millis(500));
    }

    #[test]
    fn hooks_use_session_identity_and_suppress_continuation_loops() {
        for harness in [Harness::Claude, Harness::Codex] {
            assert_eq!(
                session(harness, "PostToolUse", &json!({"session_id":"s"})),
                Some("s")
            );
            assert!(
                session(
                    harness,
                    "Stop",
                    &json!({"session_id":"s","stop_hook_active":true})
                )
                .is_none()
            );
            assert!(
                session(
                    harness,
                    "Stop",
                    &json!({"session_id":"s","stop_hook_active":"false"})
                )
                .is_none()
            );
        }
        assert_eq!(
            session(
                Harness::Cursor,
                "postToolUse",
                &json!({"conversation_id":"c"})
            ),
            Some("c")
        );
        assert!(
            session(
                Harness::Cursor,
                "stop",
                &json!({"conversation_id":"c","loop_count":1})
            )
            .is_none()
        );
        assert!(
            session(
                Harness::Cursor,
                "beforeSubmitPrompt",
                &json!({"conversation_id":"c"})
            )
            .is_none()
        );
        assert!(session(Harness::Claude, "PostToolUse", &json!({"session_id":""})).is_none());
        assert!(
            session(
                Harness::Codex,
                "PostToolUse",
                &json!({"conversation_id":"c"})
            )
            .is_none()
        );
    }

    #[test]
    fn hook_outputs_match_reviewed_golden_files() {
        let message: Message = serde_json::from_value(json!({
            "id":"msg_00000000000000000000000000", "recipient":"agt_00000000000000000000000000", "sender":"system",
            "kind":"direct", "body":"Review this change", "created_at":1,"read_at":null
        })).unwrap();
        for (harness, name, events) in [
            (
                Harness::Claude,
                "claude",
                vec!["UserPromptSubmit", "PostToolUse", "Stop"],
            ),
            (
                Harness::Codex,
                "codex",
                vec!["UserPromptSubmit", "PostToolUse", "Stop"],
            ),
            (
                Harness::Cursor,
                "cursor",
                vec!["sessionStart", "postToolUse", "stop"],
            ),
        ] {
            for event in events {
                let actual = serde_json::to_string_pretty(
                    &output(harness, event, std::slice::from_ref(&message)).unwrap(),
                )
                .unwrap()
                    + "\n";
                let expected = std::fs::read_to_string(format!(
                    "{}/tests/golden/hook-{name}-{event}.json",
                    env!("CARGO_MANIFEST_DIR")
                ))
                .unwrap();
                assert_eq!(actual, expected, "{name} {event}");
                assert!(output(harness, event, &[]).is_none());
            }
        }
    }
}

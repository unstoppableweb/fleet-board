//! Administrator-approved delivery specifications; message text never enters argv.

use std::io::{IsTerminal as _, Write as _};

use anyhow::{Result, bail};
use board_core::DeliveryChannelRegistration;
use serde_json::{Value, json};

/// A parsed `agent update --deliver` spec that remembers whether it named
/// any option, so a self-service repoint can refuse `quiet=0` as firmly as
/// `quiet=30` (a value equal to the default still asks for a change).
#[derive(Debug, Clone)]
pub(crate) struct DeliverSpec {
    pub(crate) registration: DeliveryChannelRegistration,
    pub(crate) has_options: bool,
}

pub(crate) fn parse_spec(raw: &str) -> Result<DeliverSpec, String> {
    let registration = parse(raw)?;
    let has_options = match raw.split_once(':') {
        Some(("fleet" | "webhook", spec)) => spec.contains(','),
        _ => true,
    };
    Ok(DeliverSpec {
        registration,
        has_options,
    })
}

pub(crate) fn parse(raw: &str) -> Result<DeliveryChannelRegistration, String> {
    let (kind, spec) = raw
        .split_once(':')
        .ok_or("expected exec:, webhook: or fleet:")?;
    let value = match kind {
        "exec" => {
            let mut value: Value = serde_json::from_str(spec)
                .map_err(|_| "exec requires a JSON argv array or configuration object")?;
            if value.is_array() {
                value = json!({"argv": value});
            }
            let object = value
                .as_object_mut()
                .ok_or("exec requires a JSON argv array or configuration object")?;
            if object.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "argv" | "cwd" | "env" | "timeout_secs" | "content" | "escalate_to"
                )
            }) {
                return Err("unknown exec option".into());
            }
            object.insert("kind".into(), json!("exec"));
            value
        }
        "webhook" | "fleet" => {
            let mut parts = spec.split(',');
            let target = parts.next().unwrap_or_default();
            let mut value = if kind == "webhook" {
                json!({"kind":kind, "url":target})
            } else {
                json!({"kind":kind, "session":target})
            };
            let mut seen = std::collections::HashSet::new();
            for part in parts {
                let (key, text) = part.split_once('=').ok_or("expected key=value option")?;
                if !seen.insert(key) {
                    return Err("duplicate delivery option".into());
                }
                let option_value = match (kind, key) {
                    (_, "content" | "escalate")
                    | ("webhook", "format" | "secret")
                    | ("fleet", "format") => {
                        json!(text)
                    }
                    ("fleet", "wake") => json!(text.split('|').collect::<Vec<_>>()),
                    ("fleet", "quiet") => {
                        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                            return Err("fleet quiet must be an integer from 0 to 3600".into());
                        }
                        let quiet_secs = text
                            .parse::<u32>()
                            .map_err(|_| "fleet quiet must be an integer from 0 to 3600")?;
                        json!(quiet_secs)
                    }
                    _ => return Err("unknown delivery option".into()),
                };
                let field = if kind == "fleet" && key == "quiet" {
                    "quiet_secs"
                } else if key == "escalate" {
                    "escalate_to"
                } else {
                    key
                };
                value[field] = option_value;
            }
            value
        }
        _ => return Err("expected exec:, webhook: or fleet:".into()),
    };
    let registration: DeliveryChannelRegistration =
        serde_json::from_value(value).map_err(|_| "invalid delivery configuration".to_owned())?;
    registration
        .validate()
        .map_err(|_| "invalid delivery configuration".to_owned())?;
    Ok(registration)
}

pub(crate) async fn confirm(
    channels: Vec<DeliveryChannelRegistration>,
    clear: bool,
    yes: bool,
) -> Result<Vec<DeliveryChannelRegistration>> {
    if yes || (channels.is_empty() && !clear) {
        return Ok(channels);
    }
    tokio::task::spawn_blocking(move || {
        confirm_interactive(&channels, clear)?;
        Ok(channels)
    })
    .await?
}

fn confirm_interactive(channels: &[DeliveryChannelRegistration], clear: bool) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        return Err(super::ApiError::invalid_request(
            "delivery changes require interactive confirmation; review the configuration and pass --yes"
        )
        .into());
    }
    if clear {
        approve("Remove all delivery channels")?;
    }
    for channel in channels {
        // JSON escaping makes whitespace and control characters unambiguous.
        approve(&format!(
            "Configure delivery {}",
            serde_json::to_string(channel)?
        ))?;
    }
    Ok(())
}

fn approve(description: &str) -> Result<()> {
    let mut stderr = std::io::stderr().lock();
    write!(stderr, "{description}\nApprove? [y/N] ")?;
    stderr.flush()?;
    drop(stderr);
    let mut response = String::new();
    std::io::stdin().read_line(&mut response)?;
    if !matches!(response.trim(), "y" | "Y" | "yes" | "YES") {
        bail!("delivery configuration declined");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn specs_preserve_argv_and_parse_every_kind() {
        let channel = parse(r#"exec:["/relay","a b","{agent}"]"#).unwrap();
        assert!(
            matches!(channel, DeliveryChannelRegistration::Exec { argv, .. } if argv == ["/relay", "a b", "{agent}"])
        );
        assert!(parse(r#"exec:{"argv":["/relay"],"content":"summary","timeout_secs":1}"#).is_ok());
        assert!(parse("webhook:http://127.0.0.1:4096/session/s/prompt_async,format=opencode_v1,secret=key,content=summary").is_ok());
        assert!(parse("fleet:ses_123,wake=idle|parked|stopped,content=notice").is_ok());
        assert!(parse("fleet:ses_123,wake=idle|running").is_ok());
        for invalid in [
            "exec:relay x",
            r#"exec:["relay","x{agent}"]"#,
            "fleet:ses,wake=awaiting_approval",
            "webhook:http://user:pass@localhost/",
            "webhook:http://localhost/,content=summary,content=notice",
            "fleet:ses,typo=x",
            r#"exec:{"argv":["relay"],"typo":1}"#,
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }
}

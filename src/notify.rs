//! Opt-in Slack/Discord notifications for approvals, errors, and turn ends.
//!
//! Nothing is sent unless a webhook URL is configured. Payloads contain only a
//! short, redacted summary.

use crate::config::NotificationsConfig;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Approval,
    Error,
    TurnEnd,
}

impl Event {
    fn label(self) -> &'static str {
        match self {
            Event::Approval => "approval",
            Event::Error => "error",
            Event::TurnEnd => "turn",
        }
    }
}

pub fn send(config: &NotificationsConfig, event: Event, text: &str) {
    if !enabled(config, event) {
        return;
    }
    let slack = config.slack_webhook.trim().to_string();
    let discord = config.discord_webhook.trim().to_string();
    if slack.is_empty() && discord.is_empty() {
        return;
    }
    let text = format!(
        "[{}] {}",
        event.label(),
        crate::util::text::one_line(&crate::redact::redact(text), 1_200)
    );
    let slack_payload = payload(true, &text);
    let discord_payload = payload(false, &text);
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
        {
            Ok(client) => client,
            Err(_) => return,
        };
        if !slack.is_empty() {
            let _ = client.post(slack).json(&slack_payload).send().await;
        }
        if !discord.is_empty() {
            let _ = client.post(discord).json(&discord_payload).send().await;
        }
    });
}

pub fn enabled(config: &NotificationsConfig, event: Event) -> bool {
    match event {
        Event::Approval => config.on_approval,
        Event::Error => config.on_error,
        Event::TurnEnd => config.on_turn_end,
    }
}

pub fn payload(discord: bool, text: &str) -> Value {
    if discord {
        json!({"content": text})
    } else {
        json!({"text": text})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_match_the_platform() {
        assert_eq!(payload(false, "hi")["text"], "hi");
        assert_eq!(payload(true, "hi")["content"], "hi");
    }

    #[test]
    fn event_switches_are_respected() {
        let mut config = NotificationsConfig::default();
        assert!(enabled(&config, Event::Approval));
        config.on_approval = false;
        assert!(!enabled(&config, Event::Approval));
        assert!(!config.on_turn_end);
    }
}

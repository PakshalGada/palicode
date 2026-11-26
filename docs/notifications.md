# Slack and Discord notifications

Opt-in webhook notifications for approvals, errors, and completed turns.

```toml
[notifications]
slack_webhook = "https://hooks.slack.com/services/…"
discord_webhook = "https://discord.com/api/webhooks/…"
on_approval = true
on_error = true
on_turn_end = false
```

- Messages are short, single-line summaries.
- Text is passed through the same redaction as tool output before sending.
- Nothing is sent when both webhook URLs are empty.
- Requests are fire-and-forget with a 10-second timeout; failures never block
  the agent.

//! Scheduled events (`schedules:`) and the built-in `!remind` / `!reminders` commands
//! (`reminders:`).
//!
//! ```yaml
//! schedules:
//!   - id: daily-digest              # the agent handles it with Router::event("daily-digest", ..)
//!     cron: "0 9 * * MON-FRI"       # minute hour day month weekday (seconds optional, first)
//!     timezone: Europe/Berlin       # IANA name, default UTC
//!     channel: matrix
//!     conversation: "!roomid:example.org"
//! reminders: { enabled: true, max_per_user: 10, max_hours: 168 }
//! ```
//!
//! A schedule fires an [`MessageKind::Event`](agent_core::MessageKind::Event) envelope into the
//! normal pipeline (sender `schedule/<id>`), so replies go to the configured conversation.
//! Reminders live in memory and are lost on restart.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use agent_core::notify::parse_delay;
use agent_core::prelude::*;
use agent_core::{Reminders, Sender};
use chrono::Utc;
use croner::Cron;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// One `schedules:` entry.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct ScheduleConfig {
    /// Event name (route it with `Router::event`).
    pub id: String,
    /// Cron expression, e.g. `0 9 * * MON-FRI`.
    pub cron: String,
    /// IANA time zone (default `UTC`).
    #[serde(default = "default_tz")]
    pub timezone: String,
    /// Channel and conversation the event (and the agent's reply) belong to.
    pub channel: String,
    pub conversation: String,
}

fn default_tz() -> String {
    "UTC".into()
}

/// `reminders:` config.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RemindersConfig {
    pub enabled: bool,
    pub max_per_user: usize,
    /// How far ahead reminders may be set.
    pub max_hours: u64,
}

impl Default for RemindersConfig {
    fn default() -> Self {
        Self {
            // Opt-in: enabling it adds `!remind` and the LLM `set_reminder` tool.
            enabled: false,
            max_per_user: 10,
            max_hours: 168,
        }
    }
}

impl RemindersConfig {
    pub(crate) fn store(&self) -> Option<Arc<Reminders>> {
        self.enabled.then(|| {
            Reminders::new(
                self.max_per_user,
                Duration::from_secs(self.max_hours.saturating_mul(3600)),
            )
        })
    }
}

/// A parsed schedule.
pub(crate) struct Schedule {
    config: ScheduleConfig,
    cron: Cron,
    tz: chrono_tz::Tz,
}

/// Check every schedule (cron syntax, time zone, channel).
pub(crate) fn parse(
    schedules: &[ScheduleConfig],
    channels: &[ChannelId],
) -> anyhow::Result<Vec<Schedule>> {
    schedules
        .iter()
        .map(|s| {
            let cron = Cron::from_str(&s.cron)
                .map_err(|e| anyhow::anyhow!("schedules.{}: cron `{}`: {e}", s.id, s.cron))?;
            let tz: chrono_tz::Tz = s.timezone.parse().map_err(|_| {
                anyhow::anyhow!("schedules.{}: unknown time zone `{}`", s.id, s.timezone)
            })?;
            if !channels.iter().any(|c| c.as_str() == s.channel) {
                anyhow::bail!("schedules.{}: channel `{}` is not running", s.id, s.channel);
            }
            Ok(Schedule {
                config: s.clone(),
                cron,
                tz,
            })
        })
        .collect()
}

impl std::fmt::Debug for Schedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Schedule")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Schedule {
    /// How long until the next run.
    fn next_in(&self) -> Option<Duration> {
        let now = Utc::now().with_timezone(&self.tz);
        let next = self.cron.find_next_occurrence(&now, false).ok()?;
        (next.with_timezone(&Utc) - Utc::now()).to_std().ok()
    }

    /// Fire events until `shutdown`.
    pub(crate) async fn run(self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) {
        let id = self.config.id.clone();
        loop {
            let Some(wait) = self.next_in() else {
                tracing::warn!(schedule = %id, "schedule has no future runs");
                return;
            };
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            let sender = Sender {
                id: format!("schedule/{id}"),
                display_name: Some("scheduler".into()),
                is_bot: false,
            };
            let at = Utc::now().to_rfc3339();
            let env = Envelope::new(
                uuid::Uuid::new_v4().simple().to_string(),
                self.config.channel.as_str(),
                self.config.conversation.as_str(),
                sender,
                Content::text(format!("[schedule {id}]")),
            )
            .with_event(
                id.clone(),
                serde_json::json!({ "schedule": id, "time": at }),
            );
            tracing::info!(schedule = %id, "schedule fired");
            if tx.send(env).await.is_err() {
                return;
            }
            // Don't fire twice within the same second.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// `!remind in <delay> <text>`.
pub(crate) struct RemindCommand;

#[async_trait]
impl Handler for RemindCommand {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let Some(reminders) = ctx.reminders().cloned() else {
            return Ok(Reply::text("Reminders are turned off."));
        };
        let args = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        let usage = "Usage: !remind in <time> <text>, e.g. `!remind in 2h call the bank`";
        let Some(rest) = args.strip_prefix("in ") else {
            return Ok(Reply::text(usage));
        };
        // The delay is the longest prefix that parses (e.g. "1h 30m", "10 minutes").
        let words: Vec<&str> = rest.split_whitespace().collect();
        let Some((n, delay)) = (1..words.len())
            .rev()
            .find_map(|n| parse_delay(&words[..n].join(" ")).map(|d| (n, d)))
        else {
            return Ok(Reply::text(usage));
        };
        let text = words[n..].join(" ");
        let handle = ctx.conversation_handle(msg);
        Ok(Reply::text(
            match reminders.add(handle, &msg.sender.id, delay, text) {
                Ok(r) => format!(
                    "⏰ Reminder {} set for {} UTC.",
                    r.id,
                    r.due.format("%Y-%m-%d %H:%M")
                ),
                Err(e) => format!("Can't set that reminder: {e}."),
            },
        ))
    }
}

/// `!reminders` (list) and `!reminders cancel <id>`.
pub(crate) struct RemindersCommand;

#[async_trait]
impl Handler for RemindersCommand {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply> {
        let Some(reminders) = ctx.reminders().cloned() else {
            return Ok(Reply::text("Reminders are turned off."));
        };
        let args = ctx
            .command
            .as_ref()
            .map(|c| c.args.clone())
            .unwrap_or_default();
        if let Some(id) = args.strip_prefix("cancel ") {
            let cancelled = id
                .trim()
                .parse()
                .is_ok_and(|id| reminders.cancel(&msg.sender.id, id));
            return Ok(Reply::text(if cancelled {
                "Cancelled."
            } else {
                "No such reminder."
            }));
        }
        let list = reminders.list(&msg.sender.id);
        if list.is_empty() {
            return Ok(Reply::text(
                "No reminders. Set one with `!remind in 2h <text>`.",
            ));
        }
        let lines: Vec<String> = list
            .iter()
            .map(|r| {
                format!(
                    "{} · {} UTC · {}",
                    r.id,
                    r.due.format("%Y-%m-%d %H:%M"),
                    r.text
                )
            })
            .collect();
        Ok(Reply::text(format!(
            "{}\n(cancel with `!reminders cancel <id>`)",
            lines.join("\n")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_are_validated() {
        let s = |cron: &str, tz: &str, ch: &str| ScheduleConfig {
            id: "d".into(),
            cron: cron.into(),
            timezone: tz.into(),
            channel: ch.into(),
            conversation: "c".into(),
        };
        let chans = [ChannelId::from("mem")];
        assert!(parse(&[s("0 9 * * MON-FRI", "Europe/Berlin", "mem")], &chans).is_ok());
        assert!(
            parse(&[s("nope", "UTC", "mem")], &chans)
                .unwrap_err()
                .to_string()
                .contains("cron")
        );
        assert!(
            parse(&[s("* * * * *", "Mars/Base", "mem")], &chans)
                .unwrap_err()
                .to_string()
                .contains("time zone")
        );
        assert!(
            parse(&[s("* * * * *", "UTC", "matrix")], &chans)
                .unwrap_err()
                .to_string()
                .contains("not running")
        );
        let every_minute = parse(&[s("* * * * *", "UTC", "mem")], &chans)
            .unwrap()
            .remove(0);
        assert!(every_minute.next_in().unwrap() <= Duration::from_secs(60));
    }
}

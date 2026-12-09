//! The `do_not_disturb` tool (issue #213): "do not disturb for two hours", "I'm in a
//! meeting", "quiet time for the baby's nap", "turn off do not disturb". Always on, like
//! the other device tools. This display's own setting and its meeting go to the display
//! (which combines them with its sleep hours and the household quiet time); the
//! household quiet time is set on the Core and reaches every display.

use anyhow::Result;
use async_trait::async_trait;
use rig_core::completion::ToolDefinition;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{definition, emit, parse_args, ToolCtx, VoiceTool};
use crate::dnd::MAX_QUIET_MINUTES;
use crate::llm::{DeviceAction, DndVoice, DEFAULT_MEETING_MINUTES, DEFAULT_QUIET_MINUTES};

/// Tool name.
pub(super) const DO_NOT_DISTURB: &str = "do_not_disturb";

/// The longest a display's own do-not-disturb or a meeting can be set for by voice.
const MAX_MINUTES: u32 = 24 * 60;

#[derive(Debug, Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    minutes: Option<u32>,
}

/// See the module docs.
pub(super) struct DoNotDisturb;

#[async_trait]
impl VoiceTool for DoNotDisturb {
    fn name(&self) -> &'static str {
        DO_NOT_DISTURB
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            DO_NOT_DISTURB,
            "Turn do-not-disturb on or off. While a display is in do-not-disturb its \
             notifications wait until it ends (urgent alerts still show) and timers ring \
             without the spoken announcement. Actions: `on` / `off` = this display's \
             do-not-disturb; `meeting_start` / `meeting_end` = the user is in a meeting at \
             this display (also turns its wake word off if it is set to do that); \
             `quiet_time_start` / `quiet_time_end` = a household-wide quiet time on every \
             display (e.g. a baby's nap). `minutes` = how long (omit for `on` to keep it on \
             until turned off; a meeting or quiet time defaults to an hour).",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["on", "off", "meeting_start", "meeting_end",
                                 "quiet_time_start", "quiet_time_end"],
                        "description": "What to do."
                    },
                    "minutes": {
                        "type": "integer",
                        "description": "How long, in minutes (e.g. 120 for two hours). Omit when none was said."
                    }
                },
                "required": ["action"]
            }),
        )
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use the `do_not_disturb` tool when the user asks for do not disturb, quiet, no \
             interruptions, or says they're in / out of a meeting. \"Do not disturb for two \
             hours\" is action `on` with minutes 120 on this display; \"quiet time for the whole \
             house\" or \"the baby is napping\" is `quiet_time_start`. Relay its short \
             confirmation.",
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: Args = parse_args(args, DO_NOT_DISTURB)?;
        let minutes = args.minutes.filter(|m| *m > 0);
        let (voice, reply) = match args.action.trim() {
            "on" => {
                let minutes = minutes.map(|m| m.min(MAX_MINUTES));
                let reply = match minutes {
                    Some(m) => format!("Do not disturb is on for {}.", spoken(m)),
                    None => "Do not disturb is on until you turn it off.".to_string(),
                };
                (DndVoice::Display { on: true, minutes }, reply)
            }
            "off" => (
                DndVoice::Display {
                    on: false,
                    minutes: None,
                },
                "Do not disturb is off.".to_string(),
            ),
            "meeting_start" => {
                let m = minutes.unwrap_or(DEFAULT_MEETING_MINUTES).min(MAX_MINUTES);
                (
                    DndVoice::Meeting {
                        on: true,
                        minutes: Some(m),
                    },
                    format!(
                        "Okay, you're in a meeting for {}. Notifications will wait.",
                        spoken(m)
                    ),
                )
            }
            "meeting_end" => (
                DndVoice::Meeting {
                    on: false,
                    minutes: None,
                },
                "Okay, the meeting is over.".to_string(),
            ),
            "quiet_time_start" => {
                let m = minutes
                    .unwrap_or(DEFAULT_QUIET_MINUTES)
                    .min(MAX_QUIET_MINUTES);
                (
                    DndVoice::QuietTime { minutes: Some(m) },
                    format!("Quiet time is on for every display for {}.", spoken(m)),
                )
            }
            "quiet_time_end" => (
                DndVoice::QuietTime { minutes: None },
                "Quiet time is over.".to_string(),
            ),
            other => anyhow::bail!("unknown do_not_disturb action `{other}`"),
        };
        emit(
            ctx.actions,
            DeviceAction::DoNotDisturb(voice),
            "do not disturb could change",
        )?;
        Ok(reply)
    }
}

/// "2 hours", "45 minutes" (the model rephrases it in the user's language).
fn spoken(minutes: u32) -> String {
    crate::speech::duration(
        f64::from(minutes) * 60.0,
        crate::speech::DurationStyle::Exact,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(args: Value) -> (Result<String>, Option<DeviceAction>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = DoNotDisturb.invoke(&args, &ToolCtx::new(Some(&tx))).await;
        (out, rx.try_recv().ok())
    }

    #[tokio::test]
    async fn each_action_emits_its_request() {
        let (out, action) = call(json!({ "action": "on", "minutes": 120 })).await;
        assert_eq!(out.unwrap(), "Do not disturb is on for 2 hours.");
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::Display {
                on: true,
                minutes: Some(120)
            }))
        );
        let (out, action) = call(json!({ "action": "on" })).await;
        assert_eq!(out.unwrap(), "Do not disturb is on until you turn it off.");
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::Display {
                on: true,
                minutes: None
            }))
        );
        let (_, action) = call(json!({ "action": "off", "minutes": 5 })).await;
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::Display {
                on: false,
                minutes: None
            }))
        );
        let (_, action) = call(json!({ "action": "meeting_start" })).await;
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::Meeting {
                on: true,
                minutes: Some(DEFAULT_MEETING_MINUTES)
            }))
        );
        let (_, action) = call(json!({ "action": "quiet_time_start", "minutes": 100000 })).await;
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::QuietTime {
                minutes: Some(MAX_QUIET_MINUTES)
            }))
        );
        let (_, action) = call(json!({ "action": "quiet_time_end" })).await;
        assert_eq!(
            action,
            Some(DeviceAction::DoNotDisturb(DndVoice::QuietTime {
                minutes: None
            }))
        );
        let (out, action) = call(json!({ "action": "sometimes" })).await;
        assert!(out.is_err());
        assert!(action.is_none());
    }

    #[tokio::test]
    async fn needs_a_device() {
        let out = DoNotDisturb
            .invoke(&json!({ "action": "on" }), &ToolCtx::new(None))
            .await;
        assert!(out.is_err());
    }
}

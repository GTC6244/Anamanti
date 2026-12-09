//! Alarm clock tools (issue #212): `set_alarm`, `list_alarms`, `cancel_alarm`,
//! `skip_next_alarm` and `pause_alarms_until`. Advertised with the timer tools (they
//! share the household [`TimerService`]); they change the list directly — every
//! display hears about it on its timers channel — and return what really happened.
//! Snoozing or stopping a *ringing* alarm is the zero-model alarm fast path
//! (`orchestrator/alarm.rs`), not a tool.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{Local, NaiveDate, TimeZone};
use rig_core::completion::ToolDefinition;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{definition, parse_args, parse_args_or_default, ToolCtx, VoiceTool};
use crate::timer::alarm::{describe_alarm, parse_clock, spoken_when, PlaceError};
use crate::timer::TimerService;
use crate::wyoming::protocol::alarm::{self as rule, days, AlarmStatus, SOUNDS};
use crate::wyoming::protocol::SharedAlarm;

pub(super) const SET_ALARM: &str = "set_alarm";
pub(super) const LIST_ALARMS: &str = "list_alarms";
pub(super) const CANCEL_ALARM: &str = "cancel_alarm";
pub(super) const SKIP_NEXT_ALARM: &str = "skip_next_alarm";
pub(super) const PAUSE_ALARMS_UNTIL: &str = "pause_alarms_until";

/// The alarm tools, sharing the household list.
pub(super) fn tools(timers: Arc<TimerService>) -> Vec<Arc<dyn VoiceTool>> {
    vec![
        Arc::new(SetAlarm {
            timers: timers.clone(),
        }),
        Arc::new(ListAlarms {
            timers: timers.clone(),
        }),
        Arc::new(CancelAlarm {
            timers: timers.clone(),
        }),
        Arc::new(SkipNextAlarm {
            timers: timers.clone(),
        }),
        Arc::new(PauseAlarms { timers }),
    ]
}

fn now() -> i64 {
    crate::timer::now_ms() as i64
}

/// Typed args for `set_alarm`.
#[derive(Debug, Deserialize)]
struct SetAlarmArgs {
    time: String,
    #[serde(default)]
    repeat: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    sound: Option<String>,
    #[serde(default)]
    briefing: Option<bool>,
    #[serde(default)]
    sunrise: Option<bool>,
    #[serde(default)]
    gentle: Option<bool>,
    #[serde(default)]
    snooze_minutes: Option<u32>,
}

/// Typed args for the tools that pick alarms.
#[derive(Debug, Deserialize, Default)]
struct PickArgs {
    #[serde(default)]
    ids: Vec<u32>,
    #[serde(default)]
    label: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// "the 6:45 AM weekdays alarm (id 3) on the Bedroom display"-style list for a choice.
fn which_alarms(targets: &[SharedAlarm], verb: &str) -> String {
    let list: Vec<String> = targets
        .iter()
        .map(|a| format!("id {} ({})", a.id, describe_alarm(a)))
        .collect();
    format!(
        "Nothing was {verb}: several alarms match ({}). Ask the user which one they mean. \
         If they clearly meant all of them, call the tool again with all of their ids.",
        list.join(", ")
    )
}

/// Set an alarm.
struct SetAlarm {
    timers: Arc<TimerService>,
}

#[async_trait]
impl VoiceTool for SetAlarm {
    fn name(&self) -> &'static str {
        SET_ALARM
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            SET_ALARM,
            "Set a wake-up alarm for a time of day (\"wake me up at 6:45\", \"set an alarm for \
             7 on weekdays\"). Not for a countdown (\"in 10 minutes\" is `set_timer`). Unless \
             a display is named it rings on the bedroom display (or this one when there is \
             no bedroom display).",
            json!({
                "type": "object",
                "properties": {
                    "time": {
                        "type": "string",
                        "description": "The time of day, 24-hour \"HH:MM\" (e.g. \"06:45\", \"19:00\")."
                    },
                    "repeat": {
                        "type": "string",
                        "description": "\"once\" (default), \"daily\", \"weekdays\", \"weekends\", or day names like \"mon,wed,fri\"."
                    },
                    "date": {
                        "type": "string",
                        "description": "Only for a one-off alarm on a particular day other than the next time this time comes round: \"YYYY-MM-DD\"."
                    },
                    "label": { "type": "string", "description": "Optional name, e.g. \"work\"." },
                    "display": {
                        "type": "string",
                        "description": "Only when the user names a display (e.g. \"kitchen\"). Omit otherwise."
                    },
                    "sound": {
                        "type": "string",
                        "enum": SOUNDS,
                        "description": "\"bell\" (default), \"chime\", \"beeps\", or \"music\" to wake to the household music."
                    },
                    "briefing": { "type": "boolean", "description": "Speak a morning briefing (weather, calendar, timers, alarms) after it is stopped." },
                    "sunrise": { "type": "boolean", "description": "Brighten the screen gradually before the alarm." },
                    "gentle": { "type": "boolean", "description": "Start quiet and get louder (default true)." },
                    "snooze_minutes": { "type": "integer", "minimum": 1, "maximum": 60 }
                },
                "required": ["time"]
            }),
        )
    }

    /// Covers all five alarm tools (they are always advertised together).
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Alarms are wake-up alarms at a time of day, separate from countdown timers. Use \
             `set_alarm` for \"wake me up at …\" / \"set an alarm for 7\" (convert the time to \
             24-hour HH:MM, and say \"weekdays\", \"daily\" … in `repeat`), `cancel_alarm` to \
             delete alarms, `skip_next_alarm` for \"skip tomorrow's alarm\" / \"no alarm \
             tomorrow\", and `pause_alarms_until` for \"no alarms until Monday\" (a holiday). \
             Every alarm is listed under \"Alarms right now\" with an id — answer questions \
             about alarms from that list, and pass `ids` to pick particular alarms. A new \
             alarm rings on the bedroom display unless the user names another display; say \
             which display it will ring on. Snoozing or stopping a ringing alarm is handled \
             before you are asked.",
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: SetAlarmArgs = parse_args(args, SET_ALARM)?;
        let Some((hour, minute)) = parse_clock(&args.time) else {
            anyhow::bail!("\"{}\" isn't a time of day I can read", args.time);
        };
        let repeat = non_empty(args.repeat).unwrap_or_else(|| "once".into());
        let Some(mask) = days::parse(&repeat) else {
            anyhow::bail!("\"{repeat}\" isn't a repeat I understand");
        };
        let mut template = SharedAlarm::new(0, hour, minute, mask, 0);
        if let Some(date) = non_empty(args.date).filter(|_| mask == 0) {
            if NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_err() {
                anyhow::bail!("\"{date}\" isn't a date I can read (use YYYY-MM-DD)");
            }
            template.date = date;
        }
        template.label = non_empty(args.label).unwrap_or_default();
        template.sound = non_empty(args.sound).unwrap_or_default();
        template.briefing = args.briefing.unwrap_or(false);
        template.sunrise = args.sunrise.unwrap_or(false);
        template.gentle = args.gentle.unwrap_or(true);
        if let Some(m) = args.snooze_minutes {
            template.snooze_mins = m;
        }
        let place = self
            .timers
            .alarm_place(ctx.device_id, non_empty(args.display).as_deref())
            .map_err(|e: PlaceError| anyhow::anyhow!("{e}"))?;
        let now = now();
        if template.one_off_date().is_some()
            && rule::next_occurrence(&template, now, &Local).is_none()
        {
            anyhow::bail!("that date and time have already passed");
        }
        let alarm = self
            .timers
            .add_alarm(template, &place.device_id, now)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut reply = format!("Set the {}", describe_alarm(&alarm));
        let display = if place.name.is_empty() {
            "another display".to_string()
        } else {
            format!("the {} display", place.name)
        };
        if place.bedroom_default {
            reply.push_str(&format!(
                ", ringing on {display} (alarms ring in the bedroom)"
            ));
        } else if Some(place.device_id.as_str()) != ctx.device_id {
            reply.push_str(&format!(", ringing on {display}"));
        } else {
            reply.push_str(", ringing on this display");
        }
        if let AlarmStatus::Scheduled { at_ms } = rule::status_at(&alarm, now, &Local) {
            reply.push_str(&format!(". It rings {}", spoken_when(at_ms, now, &Local)));
        }
        reply.push_str(". Tell the user which display it rings on.");
        Ok(reply)
    }
}

/// List the alarms.
struct ListAlarms {
    timers: Arc<TimerService>,
}

#[async_trait]
impl VoiceTool for ListAlarms {
    fn name(&self) -> &'static str {
        LIST_ALARMS
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            LIST_ALARMS,
            "List every alarm in the house with its id, time, repeat, display and when it \
             rings next.",
            json!({ "type": "object", "properties": {} }),
        )
    }

    async fn invoke(&self, _args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let block = self.timers.alarm_prompt_block(ctx.device_id, now());
        Ok(block
            .split_once('\n')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or(block))
    }
}

/// Delete alarms.
struct CancelAlarm {
    timers: Arc<TimerService>,
}

#[async_trait]
impl VoiceTool for CancelAlarm {
    fn name(&self) -> &'static str {
        CANCEL_ALARM
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            CANCEL_ALARM,
            "Delete alarms (\"cancel my 7 o'clock alarm\", \"delete all my alarms\"). Pass the \
             `ids` from \"Alarms right now\". For skipping just one morning use \
             `skip_next_alarm` instead.",
            json!({
                "type": "object",
                "properties": {
                    "ids": { "type": "array", "items": { "type": "integer" } },
                    "label": { "type": "string", "description": "The alarm's name, when you have no id." }
                }
            }),
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: PickArgs = parse_args_or_default(args, CANCEL_ALARM)?;
        let label = non_empty(args.label);
        let targets = self
            .timers
            .alarm_targets(&args.ids, label.as_deref(), ctx.device_id);
        if targets.is_empty() {
            return Ok(
                "No alarm matches, so nothing was deleted. Check \"Alarms right now\".".into(),
            );
        }
        if args.ids.is_empty() && label.is_none() && targets.len() > 1 {
            return Ok(which_alarms(&targets, "deleted"));
        }
        let ids: Vec<u32> = targets.iter().map(|a| a.id).collect();
        let gone = self.timers.delete_alarms(&ids);
        let names: Vec<String> = gone.iter().map(describe_alarm).collect();
        Ok(format!("Deleted the {}.", names.join(" and the ")))
    }
}

/// Skip the next occurrence.
struct SkipNextAlarm {
    timers: Arc<TimerService>,
}

#[async_trait]
impl VoiceTool for SkipNextAlarm {
    fn name(&self) -> &'static str {
        SKIP_NEXT_ALARM
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            SKIP_NEXT_ALARM,
            "Skip the next ring of alarms without deleting them (\"skip tomorrow's alarm\", \
             \"I don't need my alarm tomorrow\"). Without ids it skips the next alarm due to \
             ring (this display's first).",
            json!({
                "type": "object",
                "properties": {
                    "ids": { "type": "array", "items": { "type": "integer" } }
                }
            }),
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: PickArgs = parse_args_or_default(args, SKIP_NEXT_ALARM)?;
        let now = now();
        let ids = if args.ids.is_empty() {
            // The next alarm to ring: this display's, else anywhere's.
            let list = self.timers.alarms(now);
            let next = |here: bool| {
                list.iter()
                    .filter(|a| !here || ctx.device_id == Some(a.device_id.as_str()))
                    .find(|a| rule::status_at(a, now, &Local) != AlarmStatus::Off)
                    .map(|a| a.id)
            };
            match next(true).or_else(|| next(false)) {
                Some(id) => vec![id],
                None => return Ok("There are no alarms to skip.".into()),
            }
        } else {
            args.ids
        };
        let skipped = self.timers.skip_next_alarms(&ids, now);
        if skipped.is_empty() {
            return Ok("Those alarms aren't on, so there was nothing to skip.".into());
        }
        let parts: Vec<String> = skipped
            .iter()
            .map(|(a, at)| {
                let after = match rule::status_at(a, now, &Local) {
                    AlarmStatus::Scheduled { at_ms } => {
                        format!("; it rings again {}", spoken_when(at_ms, now, &Local))
                    }
                    _ => String::new(),
                };
                format!(
                    "skipped the {} for {}{after}",
                    describe_alarm(a),
                    spoken_when(*at, now, &Local)
                )
            })
            .collect();
        let mut text = parts.join("; ");
        if let Some(first) = text.get(0..1) {
            text = first.to_uppercase() + &text[1..];
        }
        Ok(text + ".")
    }
}

/// Typed args for `pause_alarms_until`.
#[derive(Debug, Deserialize)]
struct PauseArgs {
    date: String,
    #[serde(default)]
    time: Option<String>,
    #[serde(default)]
    ids: Vec<u32>,
}

/// Pause alarms until a date.
struct PauseAlarms {
    timers: Arc<TimerService>,
}

#[async_trait]
impl VoiceTool for PauseAlarms {
    fn name(&self) -> &'static str {
        PAUSE_ALARMS_UNTIL
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            PAUSE_ALARMS_UNTIL,
            "Pause alarms until a date, e.g. for a holiday (\"no alarms until Monday\", \"turn \
             off my alarms while we're away until the 3rd\"). Alarms ring again from that day \
             on. Without ids it pauses every alarm. Work the date out from today's date.",
            json!({
                "type": "object",
                "properties": {
                    "date": { "type": "string", "description": "The first day alarms ring again, \"YYYY-MM-DD\"." },
                    "time": { "type": "string", "description": "Optional time on that day, \"HH:MM\" (default 00:00)." },
                    "ids": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["date"]
            }),
        )
    }

    async fn invoke(&self, args: &Value, _ctx: &ToolCtx<'_>) -> Result<String> {
        let args: PauseArgs = parse_args(args, PAUSE_ALARMS_UNTIL)?;
        let Ok(date) = NaiveDate::parse_from_str(args.date.trim(), "%Y-%m-%d") else {
            anyhow::bail!("\"{}\" isn't a date I can read (use YYYY-MM-DD)", args.date);
        };
        let (h, m) = match non_empty(args.time) {
            Some(t) => parse_clock(&t).ok_or_else(|| anyhow::anyhow!("\"{t}\" isn't a time"))?,
            None => (0, 0),
        };
        let time = chrono::NaiveTime::from_hms_opt(u32::from(h), u32::from(m), 0)
            .ok_or_else(|| anyhow::anyhow!("bad time"))?;
        let until = rule::resolve_local(&Local, date, time)
            .ok_or_else(|| anyhow::anyhow!("that date can't be read in local time"))?;
        let now = now();
        if until <= now {
            return Ok("That date has already come, so nothing was paused.".into());
        }
        let changed = self.timers.pause_alarms(&args.ids, until, now);
        let when = Local
            .timestamp_millis_opt(until)
            .single()
            .map(|t| t.format("%A %B %-d").to_string())
            .unwrap_or_default();
        Ok(match changed.len() {
            0 => format!("No alarm was due to ring before {when}, so nothing changed."),
            1 => format!("Paused the {} until {when}.", describe_alarm(&changed[0])),
            n => format!("Paused {n} alarms until {when}."),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::Tools;
    use super::*;

    fn tools() -> (Tools, Arc<TimerService>) {
        let timers = Arc::new(TimerService::new());
        timers.display_seen("dev-k", "Kitchen");
        timers.display_seen("dev-b", "Bedroom");
        timers.display_room_seen("dev-b", "bedroom");
        (Tools::from_tools(super::tools(timers.clone())), timers)
    }

    fn ctx(device: &str) -> ToolCtx<'_> {
        ToolCtx {
            actions: None,
            device_id: Some(device),
        }
    }

    #[test]
    fn parse_clock_reads_common_forms() {
        assert_eq!(parse_clock("06:45"), Some((6, 45)));
        assert_eq!(parse_clock("7"), Some((7, 0)));
        assert_eq!(parse_clock("7am"), Some((7, 0)));
        assert_eq!(parse_clock("6:45 p.m."), Some((18, 45)));
        assert_eq!(parse_clock("12 am"), Some((0, 0)));
        assert_eq!(parse_clock("12:30pm"), Some((12, 30)));
        assert_eq!(parse_clock("25:00"), None);
        assert_eq!(parse_clock("13pm"), None);
    }

    #[tokio::test]
    async fn set_list_skip_pause_and_cancel_round_trip() {
        let (tools, timers) = tools();
        // Set from the kitchen: it rings in the bedroom, and says so.
        let reply = tools
            .dispatch_with(
                SET_ALARM,
                &json!({"time": "06:45", "repeat": "weekdays", "label": "work", "briefing": true}),
                &ctx("dev-k"),
            )
            .await
            .unwrap();
        assert!(
            reply.contains("6:45 AM alarm, weekdays called \"work\""),
            "{reply}"
        );
        assert!(
            reply.contains("the Bedroom display (alarms ring in the bedroom)"),
            "{reply}"
        );
        let saved = timers.alarms(now());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].device_id, "dev-b");
        assert!(saved[0].briefing);
        // Listed for the model.
        let list = tools
            .dispatch_with(LIST_ALARMS, &json!({}), &ctx("dev-k"))
            .await
            .unwrap();
        assert!(list.starts_with("This list is live"), "{list}");
        assert!(list.contains("- id 1: 6:45 AM alarm"), "{list}");
        // Skip the next one: it stays, but moves on.
        let before = rule::status_at(&saved[0], now(), &Local)
            .next_ring_ms()
            .unwrap();
        let skip = tools
            .dispatch_with(SKIP_NEXT_ALARM, &json!({}), &ctx("dev-b"))
            .await
            .unwrap();
        assert!(skip.starts_with("Skipped the 6:45 AM alarm"), "{skip}");
        let after = rule::status_at(&timers.alarms(now())[0], now(), &Local)
            .next_ring_ms()
            .unwrap();
        assert!(after > before);
        // Pause until far ahead: the weekday alarm waits.
        let far = (Local::now() + chrono::Duration::days(20)).date_naive();
        let pause = tools
            .dispatch_with(
                PAUSE_ALARMS_UNTIL,
                &json!({"date": far.format("%Y-%m-%d").to_string()}),
                &ctx("dev-b"),
            )
            .await
            .unwrap();
        assert!(pause.starts_with("Paused the 6:45 AM alarm"), "{pause}");
        let next = rule::status_at(&timers.alarms(now())[0], now(), &Local)
            .next_ring_ms()
            .unwrap();
        let far_ms = rule::resolve_local(&Local, far, chrono::NaiveTime::MIN).unwrap();
        assert!(next >= far_ms);
        // Cancel by label from another display.
        let gone = tools
            .dispatch_with(
                CANCEL_ALARM,
                &json!({"label": "the work alarm"}),
                &ctx("dev-k"),
            )
            .await
            .unwrap();
        assert!(gone.starts_with("Deleted the 6:45 AM alarm"), "{gone}");
        assert!(timers.alarms(now()).is_empty());
    }

    #[tokio::test]
    async fn vague_cancel_asks_and_bad_input_errors() {
        let (tools, timers) = tools();
        for t in ["07:00", "08:00"] {
            tools
                .dispatch_with(SET_ALARM, &json!({"time": t}), &ctx("dev-b"))
                .await
                .unwrap();
        }
        let ask = tools
            .dispatch_with(CANCEL_ALARM, &json!(null), &ctx("dev-b"))
            .await
            .unwrap();
        assert!(
            ask.starts_with("Nothing was deleted: several alarms match"),
            "{ask}"
        );
        assert_eq!(timers.alarms(now()).len(), 2);
        assert!(tools
            .dispatch_with(SET_ALARM, &json!({"time": "noonish"}), &ctx("dev-b"))
            .await
            .is_err());
        assert!(tools
            .dispatch_with(
                SET_ALARM,
                &json!({"time": "7", "display": "garage"}),
                &ctx("dev-b")
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("Bedroom, Kitchen"));
        // From an unidentified display with no bedroom known: nowhere to ring.
        let lone = Tools::from_tools(super::tools(Arc::new(TimerService::new())));
        assert!(lone
            .dispatch_with(SET_ALARM, &json!({"time": "7"}), &ToolCtx::new(None))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn an_alarm_set_in_the_bedroom_says_this_display() {
        let (tools, _) = tools();
        let reply = tools
            .dispatch_with(
                SET_ALARM,
                &json!({"time": "21:15", "repeat": "daily"}),
                &ctx("dev-b"),
            )
            .await
            .unwrap();
        assert!(
            reply.contains("9:15 PM alarm, every day, ringing on this display"),
            "{reply}"
        );
    }
}

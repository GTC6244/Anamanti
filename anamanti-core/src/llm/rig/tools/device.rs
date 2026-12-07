//! Always-on device tools: countdown timers, the output personality, and the
//! on-screen font scale. They need no provider or config — each emits a
//! [`DeviceAction`] on the per-turn sink and returns a spoken confirmation. The timer
//! tools first check the household timer list, so a cancel or adjust of a timer that
//! doesn't exist says so instead of confirming.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use rig_core::completion::ToolDefinition;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{definition, emit, parse_args, parse_args_or_default, ToolCtx, VoiceTool};
use crate::llm::{DeviceAction, FontDirection};
use crate::speech::DurationStyle;
use crate::timer::TimerService;

/// Tool name: start a countdown timer on the device.
pub(super) const SET_TIMER: &str = "set_timer";
/// Tool name: cancel one or all countdown timers on the device.
pub(super) const CANCEL_TIMER: &str = "cancel_timer";
/// Tool name: add or remove time on a running countdown timer on the device.
pub(super) const ADJUST_TIMER: &str = "adjust_timer";
/// Tool name: switch the assistant's output personality (voice style), or turn it off.
pub(super) const SET_PERSONALITY: &str = "set_personality";
/// Tool name: adjust the global on-screen font scale ("increase/decrease font").
pub(super) const ADJUST_FONT: &str = "adjust_font";
/// Tool name: the conversation is over, so stop listening after this reply.
pub(super) const END_CONVERSATION: &str = "end_conversation";

// Hard cap on a timer duration (24h), shared with the System-1 timer fast path.
use crate::timer::MAX_TIMER_SECS;

/// The always-on device tools, in advertised order. `timers` is the household timer
/// list the timer tools check before acting (absent in tests that don't need it).
pub(super) fn tools(timers: Option<Arc<TimerService>>) -> Vec<Arc<dyn VoiceTool>> {
    vec![
        Arc::new(SetTimer {
            timers: timers.clone(),
        }),
        Arc::new(CancelTimer {
            timers: timers.clone(),
        }),
        Arc::new(AdjustTimer { timers }),
        Arc::new(SetPersonality),
        Arc::new(AdjustFont),
        Arc::new(EndConversation),
    ]
}

// ---------------------------------------------------------------------------
// Ending the conversation
// ---------------------------------------------------------------------------

/// The conversation is finished: the pipeline won't reopen the mic after this reply
/// (`orchestrator::closing`). Needs no device — it only marks the turn.
struct EndConversation;

#[async_trait]
impl VoiceTool for EndConversation {
    fn name(&self) -> &'static str {
        END_CONVERSATION
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            END_CONVERSATION,
            "Stop listening after this reply: the conversation is over. Call it when the \
             user is done (\"thanks\", \"that's all\", \"no\", \"goodbye\") or when you \
             have fully answered a simple one-off request and are not asking anything back.",
            json!({ "type": "object", "properties": {} }),
        )
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "After you reply, the device keeps listening for a follow-up unless you call \
             `end_conversation`. Call it whenever the exchange is finished — the user thanks \
             you, says that's all, says no to more help, or asked a simple one-off question \
             you have fully answered. Then keep the spoken reply to the answer itself or a \
             two-or-three-word sign-off.",
        )
    }

    async fn invoke(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> Result<String> {
        Ok("The device will stop listening after this reply. Do not ask a question.".into())
    }
}

// ---------------------------------------------------------------------------
// Timers
// ---------------------------------------------------------------------------

/// Typed args for `set_timer`.
#[derive(Debug, Deserialize)]
struct SetTimerArgs {
    /// Timer length in whole seconds (the model converts "5 minutes" → 300).
    duration_seconds: u64,
    /// Optional spoken label ("pasta", "laundry").
    #[serde(default)]
    label: Option<String>,
    /// Optional display to ring on ("kitchen"); absent = the display being spoken to.
    #[serde(default)]
    display: Option<String>,
}

/// Typed args for `cancel_timer`.
#[derive(Debug, Deserialize, Default)]
struct CancelTimerArgs {
    /// The ids (from the prompt's timer list) of the timers to cancel; wins over `label`.
    #[serde(default)]
    ids: Vec<u32>,
    /// Which timer to cancel by label; absent/empty cancels per the unnamed rules.
    #[serde(default)]
    label: Option<String>,
}

/// A trimmed, non-empty label argument.
fn label_arg(label: Option<String>) -> Option<String> {
    label
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

/// What a timer is called aloud: "the pasta timer" / "the timer".
fn spoken_timer(label: Option<&str>) -> String {
    match label {
        Some(l) => format!("the {l} timer"),
        None => "the timer".to_string(),
    }
}

/// A particular timer aloud: "the pasta timer", or for an unnamed one "the timer set
/// for 10 minutes" (its length tells it apart from the others).
fn describe_timer(t: &crate::timer::Timer) -> String {
    match t.name() {
        Some(l) => format!("the {l} timer"),
        None => format!(
            "the timer set for {}",
            crate::speech::duration(t.duration_secs as f64, DurationStyle::Exact)
        ),
    }
}

/// Several timers aloud: "the pasta timer and the timer set for 5 minutes".
fn describe_timers(timers: &[crate::timer::Timer]) -> String {
    let names: Vec<String> = timers.iter().map(describe_timer).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// The ids asked for, deduplicated, in order.
fn ids_arg(ids: Vec<u32>) -> Vec<u32> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The tool result for an unspecific request that would touch several countdowns:
/// nothing is changed, and the model is told the choices so it can ask (or call again
/// with every id when the user clearly meant them all).
fn which_timers(targets: &[crate::timer::Timer], verb: &str) -> String {
    let list: Vec<String> = targets
        .iter()
        .map(|t| format!("id {} ({})", t.id, describe_timer(t)))
        .collect();
    format!(
        "Nothing was {verb}: several timers match ({}). Ask the user which one they mean. \
         If they clearly meant all of them, call the tool again with all of their ids.",
        list.join(", ")
    )
}

/// Start a countdown timer.
struct SetTimer {
    timers: Option<Arc<TimerService>>,
}

#[async_trait]
impl VoiceTool for SetTimer {
    fn name(&self) -> &'static str {
        SET_TIMER
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            SET_TIMER,
            "Start a countdown timer. Use for any \"set a timer for …\" / \"remind me in …\" \
             request. Convert the requested time to whole seconds. It rings on the display \
             being spoken to unless the user names another display.",
            json!({
                "type": "object",
                "properties": {
                    "duration_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Timer length in whole seconds (e.g. 5 minutes → 300)."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional short name for the timer, e.g. \"pasta\"."
                    },
                    "display": {
                        "type": "string",
                        "description": "Only when the user asks for the timer on another display (e.g. \"kitchen\"): that display's name. Omit otherwise."
                    }
                },
                "required": ["duration_seconds"]
            }),
        )
    }

    /// Covers all three timer tools (they are always advertised together).
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "You can start, cancel, and adjust countdown timers with the `set_timer` (convert \
             the requested time to whole seconds), `cancel_timer`, and `adjust_timer` tools. When \
             the user asks to set, start, cancel, or add/remove time on a timer, call the matching \
             tool — never say you are unable to manage timers. To add or take time off a timer \
             that is already running (\"add five minutes\", \"give me two more minutes\", \"take \
             a minute off\"), use `adjust_timer` rather than starting a new one. There can be any \
             number of timers running at once, on any display in the house. A timer rings on the \
             display it was set from unless the user names another display. Every running timer \
             is listed under \"Timers right now\" with an id — answer questions about timers \
             (which are running, how long is left, where) only from that list. To cancel or \
             adjust particular timers, pass their `ids`: work out which timers the user means \
             from the list — by name, by length (\"the ten-minute one\"), by display, by time \
             left, or several at once (\"cancel the eggs and the bread\", \"cancel all the \
             timers\" = every id). Leave the ids out only for a bare \"stop\" / \"cancel the \
             timer\" when a single timer is meant. Never cancel or change a timer the user \
             didn't ask about.",
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: SetTimerArgs = parse_args(args, SET_TIMER)?;
        let sink = ctx.require_sink("no device is connected to run a timer on right now")?;
        let secs = args.duration_seconds.clamp(1, MAX_TIMER_SECS);
        let label = label_arg(args.label);
        // A named display other than the speaking one: find it by name.
        let target = match (label_arg(args.display), &self.timers) {
            (Some(spoken), Some(timers)) => match timers.find_display(&spoken) {
                Ok((id, name)) if Some(id.as_str()) != ctx.device_id => Some((id, name)),
                Ok(_) => None,
                Err(e) if e.known.is_empty() => {
                    anyhow::bail!("there is no display called \"{spoken}\"")
                }
                Err(e) => anyhow::bail!(
                    "there is no display called \"{spoken}\"; the displays are: {}",
                    e.known.join(", ")
                ),
            },
            _ => None,
        };
        // A timer rings on a display; one that didn't identify itself would never ring
        // it. (Without the household list — unit tests — there is nothing to route.)
        if target.is_none() && ctx.device_id.is_none() && self.timers.is_some() {
            anyhow::bail!(
                "this display hasn't identified itself to the Core yet, so a timer set on it \
                 couldn't ring; try again in a moment or name another display"
            );
        }
        emit(
            Some(sink),
            DeviceAction::StartTimer {
                label: label.clone(),
                duration_secs: secs,
                display: target.as_ref().map(|(id, _)| id.clone()),
            },
            "the timer could start",
        )?;
        let spoken = crate::speech::duration(secs as f64, DurationStyle::Exact);
        let mut reply = match &label {
            Some(l) => format!("Started a {spoken} timer for {l}"),
            None => format!("Started a {spoken} timer"),
        };
        if let Some((_, name)) = target {
            reply.push_str(&format!(" on the {name} display"));
        }
        reply.push('.');
        Ok(reply)
    }
}

/// Cancel one or more countdown timers.
struct CancelTimer {
    timers: Option<Arc<TimerService>>,
}

#[async_trait]
impl VoiceTool for CancelTimer {
    fn name(&self) -> &'static str {
        CANCEL_TIMER
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            CANCEL_TIMER,
            "Cancel countdown timers, or turn off ringing ones. Pass the `ids` (from \
             \"Timers right now\") of exactly the timers the user means — one, several, or all \
             of them — on any display. With no ids it turns off whatever is ringing; if nothing \
             is ringing it cancels this display's only timer, and asks which one when there \
             are several.",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "description": "Ids of the timers to cancel, from the \"Timers right now\" list."
                    },
                    "label": {
                        "type": "string",
                        "description": "Label of the timer to cancel, when you have no id for it."
                    }
                }
            }),
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: CancelTimerArgs = parse_args_or_default(args, CANCEL_TIMER)?;
        let sink = ctx.require_sink("no device is connected to manage timers on right now")?;
        let label = label_arg(args.label);
        let ids = ids_arg(args.ids);
        let now = crate::timer::now_ms();
        // Check the live list first so the reply says what really happened.
        let targets = self
            .timers
            .as_ref()
            .map(|t| t.cancel_targets(label.as_deref(), &ids, ctx.device_id, now));
        if let Some(targets) = &targets {
            if targets.is_empty() {
                return Ok(match (&label, ids.is_empty()) {
                    (_, false) => "None of those timer ids exist, so nothing was cancelled. \
                                   Check the \"Timers right now\" list."
                        .to_string(),
                    (Some(l), true) => {
                        format!("There is no timer called {l}, so nothing was cancelled.")
                    }
                    (None, true) => "Nothing is ringing and this display has no timers, so \
                                     nothing was cancelled. Ask which timer they mean."
                        .to_string(),
                });
            }
            // A bare cancel must never wipe several countdowns at once: ask which.
            let vague = ids.is_empty() && label.is_none();
            if vague && targets.len() > 1 && !targets.iter().all(|t| t.ringing(now)) {
                return Ok(which_timers(targets, "cancelled"));
            }
        }
        emit(
            Some(sink),
            DeviceAction::CancelTimer {
                label: label.clone(),
                ids: ids.clone(),
            },
            "the timer could be cancelled",
        )?;
        let Some(targets) = targets else {
            return Ok(match &label {
                Some(l) => format!("Cancelled the {l} timer."),
                None => "Cancelled the timers.".to_string(),
            });
        };
        let (ringing, running): (Vec<_>, Vec<_>) =
            targets.into_iter().partition(|t| t.ringing(now));
        let mut parts = Vec::new();
        if !ringing.is_empty() {
            parts.push(format!("Turned off {}.", describe_timers(&ringing)));
        }
        if !running.is_empty() {
            parts.push(format!("Cancelled {}.", describe_timers(&running)));
        }
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !ringing.iter().chain(&running).any(|t| t.id == **id))
            .map(u32::to_string)
            .collect();
        if !missing.is_empty() {
            parts.push(format!(
                "(No timer has id {}, so that one wasn't cancelled.)",
                missing.join(", ")
            ));
        }
        Ok(parts.join(" "))
    }
}

/// Typed args for `adjust_timer`.
#[derive(Debug, Deserialize)]
struct AdjustTimerArgs {
    /// `"add"` (more time) or `"remove"` (less time).
    action: String,
    /// How many whole seconds to add or remove (the model converts "5 minutes" → 300).
    seconds: u64,
    /// The ids (from the prompt's timer list) of the timers to adjust; wins over `label`.
    #[serde(default)]
    ids: Vec<u32>,
    /// Which running timer to adjust by label; absent/empty adjusts per the unnamed rules.
    #[serde(default)]
    label: Option<String>,
}

/// Add or remove time on an already-running countdown timer.
struct AdjustTimer {
    timers: Option<Arc<TimerService>>,
}

#[async_trait]
impl VoiceTool for AdjustTimer {
    fn name(&self) -> &'static str {
        ADJUST_TIMER
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            ADJUST_TIMER,
            "Add or remove time on a countdown timer that is already running. Use for \
             \"add five minutes to the timer\", \"give me two more minutes\", \"take a \
             minute off the pasta timer\", etc. Do NOT use this to create a new timer — \
             use `set_timer` for that.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "remove"],
                        "description": "add = lengthen the timer; remove = shorten it."
                    },
                    "seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "How many whole seconds to add or remove (e.g. 5 minutes → 300)."
                    },
                    "ids": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "description": "Ids of the timers to adjust, from the \"Timers right now\" list."
                    },
                    "label": {
                        "type": "string",
                        "description": "Label of the timer to adjust, when you have no id for it."
                    }
                },
                "required": ["action", "seconds"]
            }),
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: AdjustTimerArgs = parse_args(args, ADJUST_TIMER)?;
        let sink = ctx.require_sink("no device is connected to manage timers on right now")?;
        // Clamp the magnitude to the timer cap so the signed delta can't overflow, then
        // sign it by the requested direction.
        let magnitude = args.seconds.clamp(1, MAX_TIMER_SECS) as i64;
        let (delta_secs, verb, preposition) = match args.action.as_str() {
            "add" => (magnitude, "Added", "to"),
            "remove" => (-magnitude, "Took", "off"),
            other => anyhow::bail!("unknown adjust_timer action `{other}`"),
        };
        let label = label_arg(args.label);
        let ids = ids_arg(args.ids);
        let targets = self.timers.as_ref().map(|t| {
            t.adjust_targets(
                label.as_deref(),
                &ids,
                ctx.device_id,
                crate::timer::now_ms(),
            )
        });
        if let Some(targets) = &targets {
            if targets.is_empty() {
                return Ok(match (&label, ids.is_empty()) {
                    (_, false) => {
                        "None of those ids is a running timer, so nothing was changed.".to_string()
                    }
                    (Some(l), true) => {
                        format!("There is no running timer called {l}, so nothing was changed.")
                    }
                    (None, true) => "There are no running timers to change.".to_string(),
                });
            }
            if ids.is_empty() && label.is_none() && targets.len() > 1 {
                return Ok(which_timers(targets, "changed"));
            }
        }
        emit(
            Some(sink),
            DeviceAction::AdjustTimer {
                label: label.clone(),
                ids,
                delta_secs,
            },
            "the timer could be adjusted",
        )?;
        let spoken = crate::speech::duration(magnitude as f64, DurationStyle::Exact);
        let what = match targets.as_deref() {
            Some([one]) => spoken_timer(one.name()),
            Some(many) => describe_timers(many),
            None => spoken_timer(label.as_deref()),
        };
        Ok(format!("{verb} {spoken} {preposition} {what}."))
    }
}

// ---------------------------------------------------------------------------
// Personality (Core-side output tuning)
// ---------------------------------------------------------------------------

/// Typed args for `set_personality`.
#[derive(Debug, Deserialize)]
struct SetPersonalityArgs {
    /// The personality to switch to (one of the names listed in the turn instructions),
    /// or "normal"/"off" to turn personality off.
    name: String,
}

/// Switch the output personality. Emits a [`DeviceAction::SetPersonality`]; the
/// orchestrator resolves it against the live catalog and applies it to the settings
/// (it takes effect on the next turn).
struct SetPersonality;

#[async_trait]
impl VoiceTool for SetPersonality {
    fn name(&self) -> &'static str {
        SET_PERSONALITY
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            SET_PERSONALITY,
            "Change the personality / voice style you speak in. This is PURE OUTPUT TUNING — it \
             changes only how your replies sound, never what you know, remember, or do. Call it \
             when the user asks you to talk like one of the available personalities, switch \
             personality, or go back to normal. The current turn's instructions list the \
             available personality names and which one is active; pass \"normal\" to turn it off.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The personality name to switch to (one of the names in the \
                                        turn instructions), or \"normal\" to turn personality off."
                    }
                },
                "required": ["name"]
            }),
        )
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "You can change the personality / voice style you speak in with the `set_personality` \
             tool (pure output tuning — it changes only how you sound, not what you know or do). \
             Call it whenever the user asks you to talk like one of the available personalities, \
             switch personality, or go back to normal. The turn's instructions list the available \
             personality names and which one is active; pass \"normal\" to turn it off.",
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: SetPersonalityArgs = parse_args(args, SET_PERSONALITY)?;
        let name = args.name.trim().to_string();
        let off = name.is_empty()
            || name.eq_ignore_ascii_case("normal")
            || name.eq_ignore_ascii_case("off")
            || name.eq_ignore_ascii_case("none");
        emit(
            ctx.actions,
            DeviceAction::SetPersonality { name: name.clone() },
            "the personality could change",
        )?;
        Ok(if off {
            "Okay, going back to my normal voice.".to_string()
        } else {
            format!("Okay — switching to the {name} personality.")
        })
    }
}

// ---------------------------------------------------------------------------
// Font scale
// ---------------------------------------------------------------------------

/// Typed args for `adjust_font`.
#[derive(Debug, Deserialize)]
struct AdjustFontArgs {
    /// `"increase"` (bigger) or `"decrease"` (smaller).
    action: String,
}

/// Step the global on-screen font scale up or down.
struct AdjustFont;

#[async_trait]
impl VoiceTool for AdjustFont {
    fn name(&self) -> &'static str {
        ADJUST_FONT
    }

    fn definition(&self) -> ToolDefinition {
        definition(
            ADJUST_FONT,
            "Make the text on the display bigger or smaller. Use ONLY when the turn \
             context says a resizable text surface is on screen; if the context says \
             the text is already at the maximum (for increase) or minimum (for \
             decrease) size, tell the user that instead of calling this tool.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["increase", "decrease"],
                        "description": "increase = make the text bigger; decrease = make it smaller."
                    }
                },
                "required": ["action"]
            }),
        )
    }

    fn guidance(&self) -> Option<&'static str> {
        Some(
            "You can make the on-screen text larger or smaller with the `adjust_font` tool \
             (action `increase` / `decrease`), but ONLY when the turn context says a resizable \
             text surface is on screen. When the user asks to increase/decrease the font, make \
             the text bigger/smaller, or says it's too small/too big to read, call `adjust_font` \
             and relay its short spoken confirmation. If the context says there is nothing to \
             resize, tell the user there's nothing on screen to resize; if it says the text is \
             already at the maximum (for increase) or minimum (for decrease), tell them that \
             instead of calling the tool.",
        )
    }

    async fn invoke(&self, args: &Value, ctx: &ToolCtx<'_>) -> Result<String> {
        let args: AdjustFontArgs = parse_args(args, ADJUST_FONT)?;
        let (dir, confirmation) = match args.action.as_str() {
            "increase" => (FontDirection::Increase, "Making the text bigger."),
            "decrease" => (FontDirection::Decrease, "Making the text smaller."),
            other => anyhow::bail!("unknown adjust_font action `{other}`"),
        };
        emit(
            ctx.actions,
            DeviceAction::AdjustFont(dir),
            "the font could change",
        )?;
        Ok(confirmation.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(
        tool: &dyn VoiceTool,
        args: Value,
        tx: Option<&crate::llm::ActionSink>,
    ) -> Result<String> {
        tool.invoke(&args, &ToolCtx::new(tx)).await
    }

    #[tokio::test]
    async fn set_timer_emits_start_action_and_confirms() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = call(
            &SetTimer { timers: None },
            json!({ "duration_seconds": 300, "label": "pasta" }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::StartTimer {
                label: Some("pasta".to_string()),
                duration_secs: 300,
                display: None,
            }
        );
        assert_eq!(out, "Started a 5 minutes timer for pasta.");
        let out = call(
            &SetTimer { timers: None },
            json!({ "duration_seconds": 3661 }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(out, "Started a 1 hour 1 minute 1 second timer.");
    }

    #[tokio::test]
    async fn set_timer_clamps_and_without_device_errors() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        call(
            &SetTimer { timers: None },
            json!({ "duration_seconds": 999999999u64 }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::StartTimer {
                label: None,
                duration_secs: MAX_TIMER_SECS,
                display: None,
            }
        );
        // No device attached → the tool reports an error the model can relay.
        let err = call(
            &SetTimer { timers: None },
            json!({ "duration_seconds": 60 }),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no device is connected to run a timer on right now"
        );
        // A closed sink → the device disconnected mid-turn.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let err = call(
            &SetTimer { timers: None },
            json!({ "duration_seconds": 60 }),
            Some(&tx),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the device disconnected before the timer could start"
        );
    }

    /// A household timer list with a pasta timer (Kitchen) and an unnamed one (Bedroom).
    fn household() -> Arc<TimerService> {
        let timers = Arc::new(TimerService::new());
        timers.display_seen("dev-k", "Kitchen");
        timers.display_seen("dev-b", "Bedroom");
        let now = crate::timer::now_ms();
        timers.start("dev-k", Some("pasta"), 600, now);
        timers.start("dev-b", None, 600, now);
        timers
    }

    #[tokio::test]
    async fn cancel_and_adjust_say_so_when_no_timer_matches() {
        let timers = Some(household());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ToolCtx {
            actions: Some(&tx),
            device_id: Some("dev-k"),
        };
        let cancel = CancelTimer {
            timers: timers.clone(),
        };
        let out = cancel
            .invoke(&json!({ "label": "eggs" }), &ctx)
            .await
            .unwrap();
        assert_eq!(
            out,
            "There is no timer called eggs, so nothing was cancelled."
        );
        let adjust = AdjustTimer { timers };
        let out = adjust
            .invoke(
                &json!({ "action": "add", "seconds": 60, "label": "eggs" }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            "There is no running timer called eggs, so nothing was changed."
        );
        assert!(rx.try_recv().is_err(), "nothing was emitted");

        // A real match is confirmed by its name and emitted.
        let out = cancel
            .invoke(&json!({ "label": "the Pasta timer" }), &ctx)
            .await
            .unwrap();
        assert_eq!(out, "Cancelled the pasta timer.");
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn cancel_by_ids_takes_just_those_and_a_vague_cancel_asks_which() {
        let timers = Arc::new(TimerService::new());
        timers.display_seen("dev-k", "Kitchen");
        let now = crate::timer::now_ms();
        let ten = timers.start("dev-k", None, 600, now);
        let five = timers.start("dev-k", None, 300, now);
        let eggs = timers.start("dev-k", Some("eggs"), 900, now);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ToolCtx {
            actions: Some(&tx),
            device_id: Some("dev-k"),
        };
        let cancel = CancelTimer {
            timers: Some(timers.clone()),
        };
        // "Cancel the timer" with three countdowns here: nothing goes, the model asks.
        let out = cancel.invoke(&json!({}), &ctx).await.unwrap();
        assert!(out.starts_with("Nothing was cancelled"), "{out}");
        assert!(out.contains(&format!("id {} (the timer set for 10 minutes)", ten.id)));
        assert!(rx.try_recv().is_err(), "nothing was emitted");
        // "Cancel the five-minute one and the eggs": exactly those ids.
        let out = cancel
            .invoke(&json!({ "ids": [five.id, eggs.id, 99] }), &ctx)
            .await
            .unwrap();
        assert_eq!(
            out,
            "Cancelled the timer set for 5 minutes and the eggs timer. \
             (No timer has id 99, so that one wasn't cancelled.)"
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::CancelTimer {
                label: None,
                ids: vec![five.id, eggs.id, 99]
            }
        );
        // Unknown ids only: nothing.
        let out = cancel.invoke(&json!({ "ids": [99] }), &ctx).await.unwrap();
        assert!(out.starts_with("None of those timer ids exist"), "{out}");
        // A vague adjust with several countdowns asks too.
        timers.start("dev-k", None, 120, now);
        let adjust = AdjustTimer {
            timers: Some(timers),
        };
        let out = adjust
            .invoke(&json!({ "action": "add", "seconds": 60 }), &ctx)
            .await
            .unwrap();
        assert!(out.starts_with("Nothing was changed"), "{out}");
    }

    #[tokio::test]
    async fn set_timer_can_target_another_display_by_name() {
        let timers = Some(household());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ToolCtx {
            actions: Some(&tx),
            device_id: Some("dev-k"),
        };
        let set = SetTimer { timers };
        let out = set
            .invoke(
                &json!({ "duration_seconds": 300, "label": "tea", "display": "bedroom" }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            "Started a 5 minutes timer for tea on the Bedroom display."
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::StartTimer {
                label: Some("tea".into()),
                duration_secs: 300,
                display: Some("dev-b".into()),
            }
        );
        // Naming the display being spoken to is just a normal timer.
        set.invoke(
            &json!({ "duration_seconds": 60, "display": "Kitchen" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            DeviceAction::StartTimer { display: None, .. }
        ));
        // A display that didn't identify itself can't ring a timer: refused, not faked.
        let anonymous = ToolCtx {
            actions: Some(&tx),
            device_id: None,
        };
        let err = set
            .invoke(&json!({ "duration_seconds": 60 }), &anonymous)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("hasn't identified itself"),
            "{err}"
        );
        assert!(rx.try_recv().is_err(), "nothing emitted");
        // An unknown display is an error naming the real ones.
        let err = set
            .invoke(
                &json!({ "duration_seconds": 60, "display": "garage" }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "there is no display called \"garage\"; the displays are: Bedroom, Kitchen"
        );
    }

    #[tokio::test]
    async fn cancel_timer_null_args_cancels_all() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = call(&CancelTimer { timers: None }, Value::Null, Some(&tx))
            .await
            .unwrap();
        assert_eq!(out, "Cancelled the timers.");
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::CancelTimer {
                label: None,
                ids: vec![]
            }
        );
        call(
            &CancelTimer { timers: None },
            json!({ "label": "pasta" }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::CancelTimer {
                label: Some("pasta".to_string()),
                ids: vec![]
            }
        );
    }

    #[tokio::test]
    async fn adjust_timer_adds_and_removes_time() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Add time to a labeled timer.
        let out = call(
            &AdjustTimer { timers: None },
            json!({ "action": "add", "seconds": 300, "label": "pasta" }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::AdjustTimer {
                label: Some("pasta".to_string()),
                ids: vec![],
                delta_secs: 300
            }
        );
        assert_eq!(out, "Added 5 minutes to the pasta timer.");

        // Remove time from all timers (no label) → a negative delta.
        let out = call(
            &AdjustTimer { timers: None },
            json!({ "action": "remove", "seconds": 60 }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::AdjustTimer {
                label: None,
                ids: vec![],
                delta_secs: -60
            }
        );
        assert_eq!(out, "Took 1 minute off the timer.");
    }

    #[tokio::test]
    async fn adjust_timer_clamps_rejects_unknown_action_and_missing_device() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // The magnitude is clamped to the 24h cap so the signed delta can't overflow.
        call(
            &AdjustTimer { timers: None },
            json!({ "action": "add", "seconds": 999999999u64 }),
            Some(&tx),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::AdjustTimer {
                label: None,
                ids: vec![],
                delta_secs: MAX_TIMER_SECS as i64
            }
        );
        // Unknown action → an error the model can relay.
        let err = call(
            &AdjustTimer { timers: None },
            json!({ "action": "halve", "seconds": 60 }),
            Some(&tx),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "unknown adjust_timer action `halve`");
        // No device attached → the tool reports an error the model can relay.
        let err = call(
            &AdjustTimer { timers: None },
            json!({ "action": "add", "seconds": 60 }),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no device is connected to manage timers on right now"
        );
    }

    #[tokio::test]
    async fn set_personality_emits_action_and_confirms() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // A named personality → emit the raw name for the orchestrator to resolve.
        let out = call(&SetPersonality, json!({ "name": "gangster" }), Some(&tx))
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::SetPersonality {
                name: "gangster".to_string()
            }
        );
        assert_eq!(out, "Okay — switching to the gangster personality.");

        // "normal" turns it off with the normal-voice confirmation.
        let off = call(&SetPersonality, json!({ "name": "normal" }), Some(&tx))
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::SetPersonality {
                name: "normal".to_string()
            }
        );
        assert_eq!(off, "Okay, going back to my normal voice.");

        // No device attached → the tool reports an error the model can relay.
        let err = call(&SetPersonality, json!({ "name": "trump" }), None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no device is connected right now");
    }

    #[tokio::test]
    async fn adjust_font_emits_direction_action_and_confirms() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = call(&AdjustFont, json!({ "action": "increase" }), Some(&tx))
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::AdjustFont(FontDirection::Increase)
        );
        assert_eq!(out, "Making the text bigger.");

        call(&AdjustFont, json!({ "action": "decrease" }), Some(&tx))
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            DeviceAction::AdjustFont(FontDirection::Decrease)
        );
    }

    #[tokio::test]
    async fn adjust_font_rejects_unknown_action_and_missing_device() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = call(&AdjustFont, json!({ "action": "zoom" }), Some(&tx))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "unknown adjust_font action `zoom`");
        // No device attached → the tool reports an error the model can relay.
        let err = call(&AdjustFont, json!({ "action": "increase" }), None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no display is connected right now");
    }
}

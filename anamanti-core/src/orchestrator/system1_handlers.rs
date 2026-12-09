//! The System-1 fast-decision fork (plans/system1-fast-decisions.md): ask the decision
//! engine, and on a confident [`Intent`] whose handler preconditions hold, answer the
//! turn here — skipping memory recall and the LLM.
//!
//! Each handler only *decides* (returns a [`FastReply`], or `None` to defer before
//! anything reaches the device, so deferring can never double-speak); the one output
//! path, [`Pipeline::speak_fast_reply`], applies the action, speaks, and closes the
//! turn under the barge-in watcher.

use std::time::Duration;

use tokio::time::Instant;

use crate::lang::{phrases, Lang};
use crate::llm::{DeviceAction, RecipeNav};
use crate::system1::{Decision, DecisionRequest, Intent, Resolution, Temporal};
use crate::timer::MAX_TIMER_SECS;
use crate::weather::{ForecastWhen, SpokenDay};
use crate::wyoming::protocol::{DeviceContext, DisplayContext};

use super::speech_out::{Delivery, FastReply};
use super::{Pipeline, TurnCtx};

/// Wall-clock budget for the System-1 weather fetch on the *fast* path. The provider's
/// own client timeout bounds a single request, but a fast-path fetch can chain a
/// geocode *then* a forecast call — up to ~20 s of dead air before it gives up. That
/// defeats the point of the fast path: a slow/flaky provider should fail over to
/// System-2 promptly, not stall the user. Bound the whole fetch here; on timeout we
/// defer, exactly as we do on any other fetch error.
pub(crate) const SYSTEM1_WEATHER_BUDGET: Duration = Duration::from_millis(2500);

impl Pipeline {
    /// Run the System-1 fork for this turn. Skipped entirely for the default `none`
    /// engine. Returns `Some((reply, delivery))` when the turn was answered on the fast
    /// path, `None` to fall through to System-2 (defer, error, no handler, or a handler
    /// precondition that failed before anything was sent). Records the decision in the
    /// turn's timing.
    pub(crate) async fn run_system1(
        &self,
        ctx: &mut TurnCtx<'_>,
        transcript: &str,
        speaker: &crate::speaker::SpeakerContext,
    ) -> Option<(String, Delivery)> {
        let engine_handle = ctx.runtime.system1.engine.clone();
        let engine = engine_handle.name().to_string();
        if engine == "none" {
            return None;
        }
        // The household timer list as of now (the Core owns the timers), so the timer
        // decisions and handlers see every display's timers.
        ctx.device_ctx.timers = self
            .settings
            .timers()
            .context_for(ctx.device_ctx.device_id.as_deref(), crate::timer::now_ms());
        let req = DecisionRequest {
            transcript: transcript.to_string(),
            // The foreground widget label ("recipe"/"weather"), so screen-relative
            // commands can route; `None` on an idle display.
            screen: ctx.device_ctx.widget_label().map(str::to_string),
            // Background timer state (running/remaining/labels), ground truth for the
            // timer_query / timer_cancel / stop_dismiss decisions (§17, §19).
            timers: ctx.device_ctx.timers.clone(),
            // Who is asking (decision D4) — resolution + household name only.
            speaker: crate::system1::SpeakerSummary {
                resolution: speaker.resolution.as_str().to_string(),
                name: speaker.reader().and(speaker.name.as_deref()).map(|n| {
                    ctx.runtime
                        .household
                        .member_matching_spoken(n)
                        .map_or_else(|| n.trim().to_string(), |m| m.name.trim().to_string())
                }),
            },
        };
        log::info!("system1 ({engine}) call: deciding on {transcript:?}");
        let t0 = Instant::now();
        let decision = engine_handle.decide(&req).await;
        let ms = t0.elapsed().as_millis();
        ctx.timing.system1_ms = Some(ms as u64);
        let r: Resolution = match decision {
            Ok(Decision::Resolve(r)) => r,
            Ok(Decision::Defer) => {
                ctx.timing.system1_outcome = Some("defer".to_string());
                log::info!("system1 ({engine}) DEFER in {ms}ms; falling through to System-2");
                return None;
            }
            Err(e) => {
                ctx.timing.system1_outcome = Some("error".to_string());
                log::warn!(
                    "system1 ({engine}) decide FAILED in {ms}ms ({e:#}); deferring to System-2"
                );
                return None;
            }
        };
        ctx.timing.system1_intent = Some(r.intent.clone());
        ctx.timing.system1_confidence = Some(r.confidence);
        log::info!(
            "system1 ({engine}) RESOLVE intent `{}` (conf {:.2}) in {ms}ms",
            r.intent,
            r.confidence,
        );
        let lang = ctx.lang.lang;
        let reply = match r.intent.parse::<Intent>() {
            // A turn in a language this intent isn't validated for defers to System-2,
            // which answers in the spoken language (plans/BilingualPlan.md §2.7).
            Ok(intent) if !crate::system1::ready_for(lang, intent) => {
                ctx.timing.system1_outcome = Some("lang-not-ready".to_string());
                log::info!(
                    "system1 ({engine}) intent `{}` isn't enabled for {lang} turns yet; \
                     deferring to System-2",
                    r.intent
                );
                return None;
            }
            Ok(intent) => {
                self.fast_reply_for(intent, ctx, transcript, r.temporal)
                    .await
            }
            Err(_) => None, // a custom config label: routable, but no handler
        };
        let Some(reply) = reply else {
            ctx.timing.system1_outcome = Some("no-handler".to_string());
            log::info!(
                "system1 ({engine}) intent `{}` has no fast-path handler; deferring to System-2",
                r.intent
            );
            return None;
        };
        // Committed: own the turn from here (never fall through → no double-speak).
        ctx.timing.path = Some("system1".to_string());
        ctx.timing.system1_outcome = Some("resolve".to_string());
        let delivery = self.speak_fast_reply(ctx, &reply).await;
        log::info!(
            "system1 ({engine}) handled intent `{}` on the fast path",
            r.intent
        );
        Some((reply.text, delivery))
    }

    /// Decide the fast-path reply for a resolved intent, or `None` to defer. Exhaustive
    /// over [`Intent`], so a new intent must choose a handler (or defer) here.
    async fn fast_reply_for(
        &self,
        intent: Intent,
        ctx: &mut TurnCtx<'_>,
        transcript: &str,
        temporal: Option<Temporal>,
    ) -> Option<FastReply> {
        let lang = ctx.lang.lang;
        match intent {
            Intent::Weather => self.weather_reply(ctx, transcript, temporal).await,
            // A display that didn't identify itself can't ring a timer → defer (the
            // LLM's `set_timer` then says so).
            Intent::Timer if ctx.device_ctx.device_id.is_none() => None,
            Intent::Timer => timer_reply(transcript, lang),
            // Clock queries answer from the wall clock (no tool, no network, no widget).
            // Always resolvable → always commit.
            Intent::Time | Intent::Date => Some(FastReply::say(spoken_clock_reply(intent, lang))),
            Intent::TimerCancel => timer_cancel_reply(Some(transcript), &ctx.device_ctx, lang),
            Intent::TimerQuery => timer_query_reply(&ctx.device_ctx, lang),
            Intent::TimerAdjust => timer_adjust_reply(transcript, &ctx.device_ctx, lang),
            Intent::WeatherDismiss | Intent::RecipeDismiss | Intent::PlaceDismiss => {
                screen_dismiss_reply(intent, &ctx.device_ctx, lang)
            }
            // The user signalled they are done: a brief ack that ends the follow-up chain
            // (a bare `audio-stop`, no `listen`), returning the device to IDLE. Always
            // resolvable (a fresh "goodbye" turn just ends cleanly).
            Intent::RecipeStep => recipe_step_reply(transcript, &ctx.device_ctx),
            Intent::RecipeIngredient => recipe_ingredient_reply(transcript, &ctx.device_ctx),
            Intent::EndSession => Some(FastReply::say(phrases::okay(lang)).ending_session()),
            Intent::StopDismiss => stop_dismiss_reply(&ctx.device_ctx, ctx.followup_depth, lang),
            // Route-only: the free-form place name needs the System-2 LLM.
            Intent::Place => None,
        }
    }

    /// The System-1 `weather` fast path: fetch the forecast for home, open the
    /// full-screen weather widget *before* speaking, then speak a short templated
    /// summary and invite a follow-up. The day comes from the transcript
    /// ([`weather_when`]): "tomorrow"/"Saturday" fetch that day's forecast. Returns `None`
    /// (defer) on a precondition that fails before anything is emitted: a day the fast
    /// path can't pin down, no provider, no home location (from the turn snapshot), or the
    /// fetch errors / exceeds [`SYSTEM1_WEATHER_BUDGET`].
    async fn weather_reply(
        &self,
        ctx: &mut TurnCtx<'_>,
        transcript: &str,
        temporal: Option<Temporal>,
    ) -> Option<FastReply> {
        let when = weather_when(transcript, temporal, chrono::Local::now().date_naive())?;
        let provider = self.weather.as_ref()?; // weather disabled → defer
        let household = &ctx.runtime.household;
        let location = household.address.weather_location().unwrap_or_default();
        if location.trim().is_empty() {
            log::debug!("system1 weather: no home location configured; deferring to System-2");
            return None;
        }
        let imperial = crate::household::units_are_imperial(household.weather_units.as_deref());
        let t0 = Instant::now();
        let report = match tokio::time::timeout(
            SYSTEM1_WEATHER_BUDGET,
            provider.fetch(&location, imperial, when),
        )
        .await
        {
            Ok(Ok(report)) => {
                ctx.timing.fetch_ms = Some(t0.elapsed().as_millis() as u64);
                log::info!(
                    "system1 weather: fetch OK in {}ms (location {location:?}, {when:?})",
                    t0.elapsed().as_millis(),
                );
                report
            }
            Ok(Err(e)) => {
                log::warn!(
                    "system1 weather fetch failed in {}ms ({e:#}); deferring to System-2",
                    t0.elapsed().as_millis(),
                );
                return None;
            }
            Err(_) => {
                log::warn!(
                    "system1 weather fetch exceeded {}ms budget; deferring to System-2",
                    SYSTEM1_WEATHER_BUDGET.as_millis(),
                );
                return None;
            }
        };
        // Spoken in the turn's language; the widget (and its frame data) stays English.
        let text = match ctx.lang.lang {
            Lang::En => weather_summary(&report),
            other => phrases::weather_summary(other, &report),
        };
        // Widget first, so the screen changes the instant the intent resolves.
        Some(FastReply::say(text).with_action(DeviceAction::ShowWeather(report)))
    }
}

/// The System-1 `timer` fast path: parse an unambiguous duration from the transcript
/// and start the timer. `None` (defer) when no clear duration is present (e.g. "cancel
/// my timer", or a free-form request) or it is out of range (0 or over
/// [`MAX_TIMER_SECS`]), so the robust System-2 timer tool still handles those. A spoken
/// name ("set a pasta timer for 10 minutes") rides along as the timer's label so the
/// display shows it; phrasing whose name can't be read cleanly also defers, so the
/// name is never silently dropped. Portuguese reads the duration in Portuguese; a named
/// Portuguese timer ("timer de macarrão") defers to System-2, which labels it.
fn timer_reply(transcript: &str, lang: Lang) -> Option<FastReply> {
    use crate::system1::TimerName;
    let secs = crate::system1::parse_duration_in(lang, transcript)?; // unclear → defer
    if secs == 0 || secs > MAX_TIMER_SECS {
        log::debug!("system1 timer: duration {secs}s out of range; deferring to System-2");
        return None;
    }
    if lang != Lang::En {
        if pt_timer_is_named(transcript) {
            log::debug!("system1 timer: named {lang} timer; deferring to System-2");
            return None;
        }
        return Some(
            FastReply::say(phrases::timer_set(lang, secs))
                .with_action(DeviceAction::StartTimer {
                    label: None,
                    duration_secs: secs,
                    display: None,
                })
                .completing_task(),
        );
    }
    let label = match crate::system1::parse_timer_name(transcript) {
        TimerName::Unnamed => None,
        TimerName::Named(name) => Some(name),
        TimerName::Unclear => {
            log::debug!("system1 timer: unclear timer name; deferring to System-2");
            return None;
        }
    };
    let text = match &label {
        Some(name) => format!(
            "{} timer set for {}.",
            capitalize(name),
            human_duration(secs)
        ),
        None => format!("Timer set for {}.", human_duration(secs)),
    };
    Some(
        FastReply::say(text)
            .with_action(DeviceAction::StartTimer {
                label,
                duration_secs: secs,
                display: None,
            })
            .completing_task(),
    )
}

/// Whether a Portuguese timer request names its timer — "timer de/do/da/pro <word>"
/// where the word isn't a number or time unit ("timer de macarrão" is named; "timer de
/// dez minutos" is not). Such requests defer so the name is never dropped.
fn pt_timer_is_named(transcript: &str) -> bool {
    let lower = transcript.to_lowercase();
    let toks: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let numeric = |t: &str| {
        t.parse::<f64>().is_ok()
            // A number word contributes a value ("dez minutos" = 600 s); a bare unit after
            // a non-number reads as one minute, so 60 means "not a number".
            || crate::system1::parse_duration_secs_pt(&format!("{t} minutos"))
                .is_some_and(|secs| secs != 60)
            || matches!(
                t,
                "um" | "uma"
                    | "meia"
                    | "meio"
                    | "hora"
                    | "horas"
                    | "minuto"
                    | "minutos"
                    | "segundo"
                    | "segundos"
            )
    };
    toks.windows(3).any(|w| {
        matches!(w[0], "timer" | "temporizador" | "cronômetro" | "cronometro")
            && matches!(w[1], "de" | "do" | "da" | "pro" | "pra" | "para")
            && !numeric(w[2])
    })
}

/// Uppercase the first letter, for a name that opens a sentence ("pasta" → "Pasta").
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The System-1 `timer_cancel` fast path: turn off what a bare "cancel my timer"
/// means and confirm. **Preconditions (ground truth):**
/// - the request names no timer (`transcript` is [`is_bare_timer_cancel`]; `None` is a
///   bare "stop" from the stop ladder). "Cancel the egg timer", "the ten-minute one",
///   "all of them" defer, so System-2 picks the timers by id and never cancels the
///   others;
/// - it means exactly what would be turned off: the ringing timers (on any display), or
///   else this display's **only** timer. With several countdowns here and nothing
///   ringing, which one is meant is a question for System-2.
fn timer_cancel_reply(
    transcript: Option<&str>,
    device_ctx: &DeviceContext,
    lang: Lang,
) -> Option<FastReply> {
    if transcript.is_some_and(|t| !is_bare_timer_cancel(t)) {
        log::debug!("system1 timer_cancel: the request names a timer; deferring to System-2");
        return None;
    }
    let timers = &device_ctx.timers;
    // A wake-up alarm ringing and no timer: "turn off the alarm" (naming it) means that
    // alarm on any display; a bare "cancel" / "stop" only this display's. A request
    // that names a timer ("stop the timer") is about the timer, never the alarm.
    let names = |nouns: &[&str]| {
        transcript.is_some_and(|t| {
            t.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| nouns.contains(&w))
        })
    };
    let says_alarm = names(ALARM_NOUNS);
    let says_timer = names(TIMER_NOUNS);
    if timers.ringing == 0
        && !says_timer
        && ((says_alarm && timers.alarms_ringing > 0) || timers.alarms_ringing_here > 0)
    {
        return Some(alarm_stop_reply(lang));
    }
    let n = timers.cancellable();
    if n == 0 || (timers.ringing == 0 && n > 1) {
        return None; // nothing of ours to cancel, or which one is ambiguous → defer
    }
    let text = phrases::timers_cancelled(lang, n > 1);
    Some(
        FastReply::say(text)
            .with_action(DeviceAction::CancelTimer {
                label: None,
                ids: Vec::new(),
            })
            .completing_task(),
    )
}

/// The words that name a wake-up alarm / a timer in a cancel request, in every
/// supported language.
const ALARM_NOUNS: &[&str] = &[
    "alarm",
    "alarms",
    "alarme",
    "alarmes",
    "despertador",
    "réveil",
];
const TIMER_NOUNS: &[&str] = &["timer", "timers", "temporizador", "minuteur", "minuterie"];

/// Turn off the ringing alarm (the stop ladder's rung 1, and a bare "turn off the
/// alarm" while one rings).
fn alarm_stop_reply(lang: Lang) -> FastReply {
    FastReply::say(phrases::alarm_stopped(lang))
        .with_action(DeviceAction::StopAlarm)
        .completing_task()
}

/// Whether a cancel request is bare — "stop the timer", "cancel my timer please",
/// "desliga o timer" — rather than naming or describing one ("cancel the egg timer",
/// "stop the ten-minute timer", "cancel all the timers"): every word is a cancel verb,
/// a timer noun, or filler, in any supported language.
fn is_bare_timer_cancel(transcript: &str) -> bool {
    const FILLER: &[&str] = &[
        // English
        "stop",
        "cancel",
        "turn",
        "off",
        "end",
        "kill",
        "clear",
        "delete",
        "remove",
        "dismiss",
        "silence",
        "shut",
        "quiet",
        "the",
        "my",
        "a",
        "that",
        "this",
        "it",
        "timer",
        "timers",
        "alarm",
        "alarms",
        "please",
        "ok",
        "okay",
        "now",
        "hey",
        "can",
        "could",
        "would",
        "will",
        "you",
        "i",
        "d",
        "ll",
        "like",
        "to",
        "want",
        "uh",
        "um",
        "just",
        "go",
        "ahead",
        "and",
        "thanks",
        "thank",
        "so",
        "oh",
        "yes",
        "yeah",
        "out",
        // Portuguese
        "cancela",
        "cancelar",
        "cancele",
        "para",
        "parar",
        "pare",
        "desliga",
        "desligar",
        "desligue",
        "o",
        "meu",
        "minha",
        "esse",
        "este",
        "isso",
        "temporizador",
        "alarme",
        "despertador",
        "por",
        "favor",
        "pode",
        "agora",
        "tá",
        "ta",
        // French
        "annule",
        "annuler",
        "annulez",
        "arrête",
        "arrêter",
        "arrêtez",
        "éteins",
        "éteindre",
        "le",
        "la",
        "l",
        "mon",
        "ma",
        "minuteur",
        "minuterie",
        "alarme",
        "réveil",
        "s",
        "il",
        "te",
        "vous",
        "plaît",
        "plait",
        "peux",
        "tu",
        "maintenant",
    ];
    let lower = transcript.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty() && words.iter().all(|w| FILLER.contains(w))
}

/// The System-1 `timer_query` fast path: answer "how much time is left?" from the
/// Core's timer list when there is just one timer, or say there are no timers when none
/// is running. With several timers one "time left" would hide the others ("which
/// timers are running?"), so it defers to System-2, whose prompt lists every timer.
fn timer_query_reply(device_ctx: &DeviceContext, lang: Lang) -> Option<FastReply> {
    if !device_ctx.timers.any_running() {
        return Some(FastReply::say(phrases::no_timers(lang)));
    }
    if device_ctx.timers.running > 1 {
        return None;
    }
    Some(FastReply::say(phrases::timer_remaining(
        lang,
        device_ctx.timers.next_remaining_secs,
    )))
}

/// The System-1 `timer_adjust` fast path: add or remove time on the running timer.
/// **Preconditions (ground truth):** exactly one timer is running (so a bare, unlabeled
/// "add five minutes" is unambiguous — with zero or several running, or a labeled
/// request, defer to System-2's `adjust_timer` tool), and the transcript carries an
/// unambiguous signed delta ([`parse_timer_adjust`]). The signed magnitude is clamped to
/// the shared cap so the delta can't overflow the device's deadline math.
fn timer_adjust_reply(
    transcript: &str,
    device_ctx: &DeviceContext,
    lang: Lang,
) -> Option<FastReply> {
    if device_ctx.timers.running != 1 {
        return None; // nothing to adjust, or ambiguous which timer → defer
    }
    let delta = crate::system1::parse_timer_adjust_in(lang, transcript)?; // unclear → defer
    let magnitude = delta.unsigned_abs().min(MAX_TIMER_SECS);
    if magnitude == 0 {
        return None;
    }
    let delta_secs = if delta < 0 {
        -(magnitude as i64)
    } else {
        magnitude as i64
    };
    let text = phrases::timer_adjusted(lang, delta > 0, magnitude);
    Some(
        FastReply::say(text)
            .with_action(DeviceAction::AdjustTimer {
                label: None,
                ids: Vec::new(),
                delta_secs,
            })
            .completing_task(),
    )
}

/// The System-1 `weather_dismiss` / `recipe_dismiss` / `place_dismiss` fast path: close
/// the named screen and give a brief ack. **Precondition:** that screen must actually be
/// the foreground widget (ground truth from `device_ctx`), else defer — "close the
/// recipe" with no recipe up is meaningless and better handled by System-2.
fn screen_dismiss_reply(
    intent: Intent,
    device_ctx: &DeviceContext,
    lang: Lang,
) -> Option<FastReply> {
    let action = match (intent, device_ctx.widget.as_ref()) {
        (Intent::WeatherDismiss, Some(DisplayContext::Weather(_))) => DeviceAction::DismissWeather,
        (Intent::RecipeDismiss, Some(DisplayContext::Recipe(_))) => DeviceAction::DismissRecipe,
        (Intent::PlaceDismiss, Some(DisplayContext::Place(_))) => DeviceAction::DismissPlace,
        _ => return None,
    };
    Some(
        FastReply::say(phrases::okay(lang))
            .with_action(action)
            .completing_task(),
    )
}

/// The System-1 `recipe_step` fast path: jump the recipe screen to a step — the device
/// switches to the Steps tab, scrolls that step into view and highlights it — and
/// **reads the step aloud** from the step lines the device reported.
/// **Preconditions (ground truth):** a recipe is the foreground widget, and the
/// transcript names a step that [`parse_recipe_step`](crate::system1::parse_recipe_step)
/// can resolve against the device-reported highlighted step and step count; otherwise
/// defer to System-2's `recipe_control` tool.
fn recipe_step_reply(transcript: &str, device_ctx: &DeviceContext) -> Option<FastReply> {
    let Some(DisplayContext::Recipe(screen)) = device_ctx.widget.as_ref() else {
        return None; // no recipe on screen → defer
    };
    let step =
        crate::system1::parse_recipe_step(transcript, screen.highlighted_step, screen.step_count)?;
    Some(
        FastReply::say(recipe_step_speech(step, &screen.steps))
            .with_action(DeviceAction::RecipeControl(RecipeNav::Step(step))),
    )
}

/// What to say for a step jump: "Step 3. Chop the onion." — the step's own text when
/// the device sent it, else (an older device, or a step past the Core-side line cap)
/// the bare "Here's step 3."
fn recipe_step_speech(step: u32, steps: &[String]) -> String {
    let text = (step as usize)
        .checked_sub(1)
        .and_then(|i| steps.get(i))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    match text {
        Some(text) if text.ends_with(['.', '!', '?']) => format!("Step {step}. {text}"),
        Some(text) => format!("Step {step}. {text}."),
        None => format!("Here's step {step}."),
    }
}

/// The System-1 `recipe_ingredient` fast path — a **conditional lookup**: answer "how
/// many tomatoes do I need?" straight from the ingredient lines the device reported for
/// the recipe on screen. **Preconditions (ground truth):** a recipe is the foreground
/// widget and [`match_recipe_ingredients`](crate::system1::match_recipe_ingredients)
/// finds the asked-about line(s); otherwise defer to System-2, whose prompt carries the
/// full ingredient list and steps (so substitutions, totals across steps, or an
/// ingredient named differently still get answered).
fn recipe_ingredient_reply(transcript: &str, device_ctx: &DeviceContext) -> Option<FastReply> {
    let Some(DisplayContext::Recipe(screen)) = device_ctx.widget.as_ref() else {
        return None; // no recipe on screen → defer
    };
    let hits = crate::system1::match_recipe_ingredients(transcript, &screen.ingredients)?;
    let list = match hits.as_slice() {
        [one] => one.to_string(),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
        [] => return None,
    };
    let list = list.trim_end_matches(['.', ' ']);
    Some(FastReply::say(format!("The recipe calls for {list}.")))
}

/// The System-1 `stop_dismiss` fast path: a bare "stop"/"cancel"/"never mind" whose
/// target is not named. The **deterministic priority ladder** picks the referent from
/// live device state (ground truth) — the classifier never chooses it (§17). A rung
/// with no valid target falls through; if nothing matches, return `None` (the
/// **ground-truth veto**) so the turn defers to System-2 rather than guessing.
///
/// Rung 1 is this display's ringing alarm (issue #212) or a ringing timer; rung 3 (media *playing*)
/// is parked until that signal is reported (§19.7); rung 2 (running timer), rung 4
/// (open screen), and rung 5 (end an active follow-up) are live.
fn stop_dismiss_reply(
    device_ctx: &DeviceContext,
    followup_depth: u32,
    lang: Lang,
) -> Option<FastReply> {
    // Rung 1: this display's ringing alarm — the loudest thing here wins. Another
    // display's alarm is never what a bare "stop" means (only "turn off the alarm",
    // which names it). A repeating alarm keeps its next occurrence.
    if device_ctx.timers.alarms_ringing_here > 0 && device_ctx.timers.ringing == 0 {
        return Some(alarm_stop_reply(lang));
    }
    // Rungs 1–2: a ringing timer (any display) or one of this display's timers → turn
    // it off. Another display's countdown is never what a bare "stop" means.
    if device_ctx.timers.cancellable() > 0 {
        return timer_cancel_reply(None, device_ctx, lang);
    }
    // Rung 4: an open screen → dismiss it.
    let dismiss = match device_ctx.widget {
        Some(DisplayContext::Weather(_)) => Some(Intent::WeatherDismiss),
        Some(DisplayContext::Recipe(_)) => Some(Intent::RecipeDismiss),
        Some(DisplayContext::Place(_)) => Some(Intent::PlaceDismiss),
        // The music player has no System-1 dismiss intent — defer to the LLM, whose
        // `music_screen` / `spotify_control` tools cover close vs. stop-the-music.
        Some(DisplayContext::Music(_)) => None,
        // The camera view is closed by the camera fast path (which runs before System-1);
        // anything that reaches here defers to the LLM's `close_camera` tool.
        Some(DisplayContext::Camera(_)) => None,
        // The diagnostics and enrollment screens are suppressing contexts that never
        // reach here (the turn short-circuits earlier), and have no voice dismiss.
        Some(DisplayContext::Diagnostics) | Some(DisplayContext::Enroll(_)) | None => None,
    };
    if let Some(intent) = dismiss {
        return screen_dismiss_reply(intent, device_ctx, lang);
    }
    // Rung 5: mid-conversation with nothing active → end the follow-up chain.
    if followup_depth > 0 {
        return Some(FastReply::say(phrases::okay(lang)).ending_session());
    }
    // Ground-truth veto: nothing to act on → defer to System-2.
    None
}

/// A short spoken reply for the System-1 `time` / `date` clock intents, formatted from
/// the Mac's wall clock. `Time` → "It's 3:45 PM."; anything else → today's date.
fn spoken_clock_reply(intent: Intent, lang: Lang) -> String {
    let now = chrono::Local::now();
    match intent {
        Intent::Time => phrases::time_now(lang, &now),
        _ => phrases::date_today(lang, &now),
    }
}

/// A speakable English duration, e.g. `600` → "10 minutes" (the shared
/// [`phrases::duration`] timer phrasing; the legacy-equality test below pins it).
fn human_duration(secs: u64) -> String {
    phrases::duration(Lang::En, secs)
}

/// Which forecast slice the System-1 weather fast path should fetch, or `None` to defer
/// to System-2. The day comes from the transcript ([`crate::weather::spoken_day`]); the
/// router's confident `temporal` only decides the ambiguous case: a forecast ask that
/// names no day the fast path can read ("what's the forecast", "will it rain later")
/// defers, so it is never answered with today's conditions.
fn weather_when(
    transcript: &str,
    temporal: Option<Temporal>,
    today: chrono::NaiveDate,
) -> Option<ForecastWhen> {
    let spoken = crate::weather::spoken_day(transcript, today);
    let when = match (spoken, temporal) {
        (SpokenDay::Unspecified, Some(Temporal::Future)) => None,
        (s, _) => s.forecast_when(),
    };
    if when.is_none() {
        log::info!(
            "system1 weather: can't pin a single day ({spoken:?}, temporal {temporal:?}); \
             deferring to System-2"
        );
    }
    when
}

/// A short, speakable one-line summary of a forecast for the System-1 weather fast path
/// (the full detail is on the widget). Metric/imperial follows the report's units. A
/// future-day report (`when_label` set) speaks that day's summary, not "it's N° now".
pub(crate) fn weather_summary(report: &crate::weather::WeatherReport) -> String {
    if !report.when_label.is_empty() {
        return crate::weather::render_confirmation(report, true);
    }
    let deg = if report.units == "imperial" {
        "°F"
    } else {
        "°C"
    };
    let c = &report.current;
    let lead = {
        let d = c.description.trim();
        if d.is_empty() {
            String::new()
        } else {
            format!("{d}, ")
        }
    };
    format!(
        "{lead}it's {}{deg} in {}. Today's high is {}{deg}, low {}{deg}.",
        c.temp, report.location_label, c.high, c.low
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::{PlaceScreen, RecipeScreen, TimerContext};

    /// A context with `running` timers, all on this display, none ringing.
    fn ctx_with(widget: Option<DisplayContext>, running: u32) -> DeviceContext {
        DeviceContext {
            widget,
            timers: TimerContext {
                running,
                here: running,
                ringing: 0,
                next_remaining_secs: (running > 0).then_some(90),
                labels: Vec::new(),
                alarms_ringing: 0,
                alarms_ringing_here: 0,
            },
            ..Default::default()
        }
    }

    /// A context whose `running` timers all ring on another display; `ringing` of them
    /// are ringing.
    fn ctx_elsewhere(widget: Option<DisplayContext>, running: u32, ringing: u32) -> DeviceContext {
        DeviceContext {
            widget,
            timers: TimerContext {
                running,
                here: 0,
                ringing,
                next_remaining_secs: Some(90),
                labels: Vec::new(),
                alarms_ringing: 0,
                alarms_ringing_here: 0,
            },
            ..Default::default()
        }
    }

    #[test]
    fn stop_never_cancels_another_displays_countdown() {
        let weather = Some(DisplayContext::Weather(Default::default()));
        // A kitchen countdown and a weather screen here: "stop" closes the screen.
        let r = stop_dismiss_reply(&ctx_elsewhere(weather, 1, 0), 0, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::DismissWeather)));
        // Nothing of ours to cancel: a bare "cancel my timer" defers to System-2.
        assert!(timer_cancel_reply(None, &ctx_elsewhere(None, 2, 0), Lang::En).is_none());
        // A timer ringing on another display: "stop" turns it off (from anywhere).
        let r = stop_dismiss_reply(&ctx_elsewhere(None, 2, 1), 0, Lang::En).unwrap();
        assert!(matches!(
            r.action,
            Some(DeviceAction::CancelTimer { label: None, .. })
        ));
        assert_eq!(r.text, "Okay, I've cancelled your timer.");
    }

    #[test]
    fn a_cancel_that_names_or_picks_a_timer_defers_to_system2() {
        // The bug: "cancel the egg timer" with three timers here cancelled all three.
        let three = ctx_with(None, 3);
        for named in [
            "I'd like you to turn off, uh, cancel the egg timer.",
            "Cancel the timer for eggs.",
            "stop the ten minute timer",
            "cancel all the timers",
            "cancela o timer do arroz",
        ] {
            assert!(!is_bare_timer_cancel(named), "{named}");
            assert!(timer_cancel_reply(Some(named), &ctx_with(None, 1), Lang::En).is_none());
        }
        for bare in [
            "Cancel timer.",
            "Stop the timer, please.",
            "desliga o timer",
            "Annule la minuterie",
        ] {
            assert!(is_bare_timer_cancel(bare), "{bare}");
        }
        // Bare, but several countdowns here and nothing ringing: which one? → System-2.
        assert!(timer_cancel_reply(Some("cancel the timer"), &three, Lang::En).is_none());
        assert!(stop_dismiss_reply(&three, 0, Lang::En).is_none());
        // Bare with something ringing: turn the alarm off.
        let mut ringing = three.clone();
        ringing.timers.ringing = 1;
        assert!(timer_cancel_reply(Some("stop"), &ringing, Lang::En).is_some());
    }

    #[test]
    fn timer_query_defers_when_several_timers_run() {
        assert!(timer_query_reply(&ctx_with(None, 3), Lang::En).is_none());
        assert!(timer_query_reply(&ctx_with(None, 1), Lang::En).is_some());
    }

    #[test]
    fn task_fast_paths_close_the_mic_and_lookups_do_not() {
        assert!(
            timer_reply("set a timer for 10 minutes", Lang::En)
                .unwrap()
                .task_done
        );
        assert!(
            timer_cancel_reply(Some("cancel the timer"), &ctx_with(None, 1), Lang::En)
                .unwrap()
                .task_done
        );
        assert!(
            timer_adjust_reply(
                "add five minutes to the timer",
                &ctx_with(None, 1),
                Lang::En
            )
            .unwrap()
            .task_done
        );
        let weather = Some(DisplayContext::Weather(Default::default()));
        assert!(
            screen_dismiss_reply(Intent::WeatherDismiss, &ctx_with(weather, 0), Lang::En)
                .unwrap()
                .task_done
        );
        assert!(
            !timer_query_reply(&ctx_with(None, 1), Lang::En)
                .unwrap()
                .task_done
        );
    }

    #[test]
    fn weather_when_selects_the_spoken_day_or_defers() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(); // a Wednesday
        let day = |d| {
            Some(ForecastWhen::Day(
                chrono::NaiveDate::from_ymd_opt(2026, 10, d).unwrap(),
            ))
        };

        // Present / no day named: current conditions, as before.
        assert_eq!(
            weather_when("what's the weather", None, today),
            Some(ForecastWhen::Now)
        );
        assert_eq!(
            weather_when("what's the weather", Some(Temporal::Present), today),
            Some(ForecastWhen::Now)
        );
        assert_eq!(
            weather_when("will it rain today", Some(Temporal::Future), today),
            Some(ForecastWhen::Now)
        );

        // The bug: a named future day must fetch that day, whatever the temporal says.
        for t in [None, Some(Temporal::Present), Some(Temporal::Future)] {
            assert_eq!(
                weather_when("what's the weather tomorrow", t, today),
                day(22)
            );
            assert_eq!(weather_when("weather on Saturday", t, today), day(24));
        }

        // A confident forecast ask with no readable day defers rather than show today.
        assert_eq!(
            weather_when("what's the forecast", Some(Temporal::Future), today),
            None
        );
        // Spans / multiple days always defer.
        assert_eq!(weather_when("weather this weekend", None, today), None);
        assert_eq!(
            weather_when("weather today and tomorrow", None, today),
            None
        );
    }

    #[test]
    fn weather_summary_speaks_the_requested_day() {
        let mut report = crate::weather::WeatherReport {
            location_label: "Austin, Texas".into(),
            units: "imperial".into(),
            current: crate::weather::CurrentConditions {
                temp: 70,
                high: 75,
                low: 55,
                description: "rain".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let now = weather_summary(&report);
        assert!(
            now.contains("it's 70°F") && now.contains("Today's high"),
            "{now}"
        );

        report.when_label = "Thu, Oct 22".into();
        let future = weather_summary(&report);
        assert!(future.starts_with("Thu, Oct 22 will be rain"), "{future}");
        assert!(!future.contains("Today"), "{future}");
        assert!(future.contains("high of 75"), "{future}");
    }

    #[test]
    fn timer_reply_respects_the_shared_cap() {
        assert!(timer_reply("set a timer for 10 minutes", Lang::En).is_some());
        assert!(timer_reply("set a timer for 25 hours", Lang::En).is_none());
        assert!(timer_reply("set a timer", Lang::En).is_none());
    }

    #[test]
    fn timer_reply_carries_the_spoken_name_as_the_label() {
        let reply = timer_reply("set a pasta timer for 10 minutes", Lang::En).expect("resolves");
        assert_eq!(reply.text, "Pasta timer set for 10 minutes.");
        assert!(matches!(
            reply.action.as_ref(),
            Some(DeviceAction::StartTimer { label: Some(l), duration_secs: 600, display: None }) if l == "pasta"
        ));
        let plain = timer_reply("set a timer for 10 minutes", Lang::En).expect("resolves");
        assert!(matches!(
            plain.action.as_ref(),
            Some(DeviceAction::StartTimer { label: None, .. })
        ));
        // A name we can't read cleanly defers, so System-2 labels it instead of dropping it.
        assert!(timer_reply("remind me in 10 minutes to check the oven", Lang::En).is_none());
    }

    #[test]
    fn timer_adjust_resolves_only_with_one_timer_and_a_clear_signed_delta() {
        // One running timer + a clear "add" → a positive delta and a spoken confirmation.
        let r = timer_adjust_reply(
            "add five minutes to the timer",
            &ctx_with(None, 1),
            Lang::En,
        )
        .unwrap();
        assert!(matches!(
            r.action,
            Some(DeviceAction::AdjustTimer {
                label: None,
                delta_secs: 300,
                ..
            })
        ));
        assert_eq!(r.text, "Added 5 minutes to your timer.");
        // "take a minute off" → a negative delta.
        let r = timer_adjust_reply("take a minute off the timer", &ctx_with(None, 1), Lang::En)
            .unwrap();
        assert!(matches!(
            r.action,
            Some(DeviceAction::AdjustTimer {
                label: None,
                delta_secs: -60,
                ..
            })
        ));
        assert_eq!(r.text, "Took 1 minute off your timer.");
        // No timer running → defer.
        assert!(timer_adjust_reply("add five minutes", &ctx_with(None, 0), Lang::En).is_none());
        // Several timers → ambiguous which one → defer.
        assert!(timer_adjust_reply("add five minutes", &ctx_with(None, 2), Lang::En).is_none());
        // One timer but no clear direction (absolute "set to") → defer.
        assert!(timer_adjust_reply(
            "change the timer to ten minutes",
            &ctx_with(None, 1),
            Lang::En
        )
        .is_none());
    }

    #[test]
    fn place_dismiss_routes_directly_when_the_card_is_open() {
        let place = Some(DisplayContext::Place(PlaceScreen::default()));
        let r = screen_dismiss_reply(Intent::PlaceDismiss, &ctx_with(place, 0), Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::DismissPlace)));
        // Nothing open → defer.
        assert!(screen_dismiss_reply(Intent::PlaceDismiss, &ctx_with(None, 0), Lang::En).is_none());
    }

    fn recipe_ctx(highlighted_step: u32) -> DeviceContext {
        ctx_with(
            Some(DisplayContext::Recipe(RecipeScreen {
                title: "Salsa".to_string(),
                step_count: 5,
                highlighted_step,
                ingredients: vec!["4 ripe tomatoes, chopped".into(), "1 onion".into()],
                ..Default::default()
            })),
            0,
        )
    }

    #[test]
    fn recipe_step_jumps_and_highlights_only_with_a_recipe_up() {
        let r = recipe_step_reply("go to step three", &recipe_ctx(0)).unwrap();
        assert_eq!(r.text, "Here's step 3.");
        assert!(matches!(
            r.action,
            Some(DeviceAction::RecipeControl(RecipeNav::Step(3)))
        ));
        let r = recipe_step_reply("next step", &recipe_ctx(3)).unwrap();
        assert!(matches!(
            r.action,
            Some(DeviceAction::RecipeControl(RecipeNav::Step(4)))
        ));
        // Out of range, unparseable, or no recipe on screen → defer.
        assert!(recipe_step_reply("go to step 9", &recipe_ctx(0)).is_none());
        assert!(recipe_step_reply("scroll down", &recipe_ctx(0)).is_none());
        assert!(recipe_step_reply("go to step 2", &ctx_with(None, 0)).is_none());
    }

    #[test]
    fn recipe_step_reads_the_step_aloud_when_the_device_sent_it() {
        let mut ctx = recipe_ctx(1);
        if let Some(DisplayContext::Recipe(screen)) = ctx.widget.as_mut() {
            screen.steps = vec![
                "Chop the tomatoes.".into(),
                "  Stir in the lime juice  ".into(),
            ];
        }
        let r = recipe_step_reply("next step", &ctx).unwrap();
        assert_eq!(r.text, "Step 2. Stir in the lime juice.");
        let r = recipe_step_reply("go to step 1", &ctx).unwrap();
        assert_eq!(r.text, "Step 1. Chop the tomatoes.");
        // A step past the reported lines (an older device / the line cap) → bare jump.
        let r = recipe_step_reply("go to step 4", &ctx).unwrap();
        assert_eq!(r.text, "Here's step 4.");
    }

    #[test]
    fn recipe_ingredient_answers_from_the_on_screen_lines() {
        let r = recipe_ingredient_reply("how many tomatoes do I need", &recipe_ctx(0)).unwrap();
        assert_eq!(r.text, "The recipe calls for 4 ripe tomatoes, chopped.");
        assert!(r.action.is_none());
        // Not in the recipe, or no recipe up → defer to System-2.
        assert!(recipe_ingredient_reply("how much butter", &recipe_ctx(0)).is_none());
        assert!(recipe_ingredient_reply("how many tomatoes", &ctx_with(None, 0)).is_none());
    }

    #[test]
    fn stop_ladder_turns_a_ringing_alarm_off_first() {
        let mut ctx = ctx_with(None, 1);
        // Another display's alarm ringing: a bare "stop" here means this display's
        // timer, not the alarm upstairs.
        ctx.timers.alarms_ringing = 1;
        let r = stop_dismiss_reply(&ctx, 0, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::CancelTimer { .. })));
        // This display's alarm ringing: rung 1.
        ctx.timers.alarms_ringing_here = 1;
        let r = stop_dismiss_reply(&ctx, 0, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::StopAlarm)));
        assert_eq!(r.text, "Alarm off.");
        // "Turn off the alarm" (timer_cancel) names it, so it reaches any display's.
        ctx.timers.alarms_ringing_here = 0;
        let r = timer_cancel_reply(Some("turn off the alarm"), &ctx, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::StopAlarm)));
        let r = timer_cancel_reply(Some("desliga o despertador"), &ctx, Lang::PtBr).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::StopAlarm)));
        // "Stop the timer" means this display's timer, not the alarm upstairs — nor
        // this display's own alarm.
        let r = timer_cancel_reply(Some("stop the timer"), &ctx, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::CancelTimer { .. })));
        ctx.timers.alarms_ringing_here = 1;
        let r = timer_cancel_reply(Some("stop the timer"), &ctx, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::CancelTimer { .. })));
        // A bare "cancel" with this display's alarm ringing: the alarm.
        let r = timer_cancel_reply(Some("cancel"), &ctx, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::StopAlarm)));
        ctx.timers.alarms_ringing_here = 0;
        // A ringing timer still wins (it is what "stop" meant before alarms existed).
        ctx.timers.ringing = 1;
        let r = stop_dismiss_reply(&ctx, 0, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::CancelTimer { .. })));
    }

    #[test]
    fn stop_ladder_prefers_a_running_timer_then_a_screen_then_ending_the_chain() {
        let r = stop_dismiss_reply(&ctx_with(None, 1), 0, Lang::En).unwrap();
        assert!(matches!(
            r.action,
            Some(DeviceAction::CancelTimer { label: None, .. })
        ));
        let place = Some(DisplayContext::Place(PlaceScreen::default()));
        let r = stop_dismiss_reply(&ctx_with(place, 0), 0, Lang::En).unwrap();
        assert!(matches!(r.action, Some(DeviceAction::DismissPlace)));
        let r = stop_dismiss_reply(&ctx_with(None, 0), 2, Lang::En).unwrap();
        assert!(r.end_session && r.action.is_none());
        assert!(stop_dismiss_reply(&ctx_with(None, 0), 0, Lang::En).is_none());
    }

    #[test]
    fn human_duration_reads_naturally() {
        assert_eq!(human_duration(600), "10 minutes");
        assert_eq!(human_duration(5400), "1 hour 30 minutes");
        assert_eq!(human_duration(90), "1 minute 30 seconds");
        assert_eq!(human_duration(0), "0 seconds");
    }

    /// The humanizer this module used before it moved onto `crate::speech::duration`
    /// (D11), kept as the oracle: the timer confirmations must read exactly as before.
    fn legacy_human_duration(secs: u64) -> String {
        let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
        let unit = |n: u64, singular: &str| {
            if n == 1 {
                format!("1 {singular}")
            } else {
                format!("{n} {singular}s")
            }
        };
        let mut parts = Vec::new();
        if h > 0 {
            parts.push(unit(h, "hour"));
        }
        if m > 0 {
            parts.push(unit(m, "minute"));
        }
        if s > 0 {
            parts.push(unit(s, "second"));
        }
        if parts.is_empty() {
            return "0 seconds".to_string();
        }
        parts.join(" ")
    }

    #[test]
    fn human_duration_matches_the_legacy_output_exactly() {
        // Every second up to 2 h 1 min, then a sweep out past the 24 h timer cap.
        let secs = (0..=7_260).chain((7_261..=200_000).step_by(37));
        for s in secs {
            assert_eq!(human_duration(s), legacy_human_duration(s), "{s}s");
        }
    }

    #[test]
    fn portuguese_named_timers_defer_so_the_name_is_kept() {
        assert!(pt_timer_is_named(
            "coloca um timer de macarrão de dez minutos"
        ));
        assert!(pt_timer_is_named("timer do frango de 20 minutos"));
        assert!(!pt_timer_is_named("coloca um timer de dez minutos"));
        assert!(!pt_timer_is_named("timer de 10 minutos"));
        assert!(!pt_timer_is_named("timer de meia hora"));
        assert!(timer_reply("coloca um timer de macarrão de dez minutos", Lang::PtBr).is_none());
        assert!(timer_reply("coloca um timer de dez minutos", Lang::PtBr).is_some());
    }

    #[test]
    fn portuguese_turns_get_portuguese_fast_replies() {
        let r = timer_reply("coloca um timer de dez minutos", Lang::PtBr).unwrap();
        assert_eq!(r.text, "Timer de 10 minutos iniciado.");
        assert!(matches!(
            r.action,
            Some(DeviceAction::StartTimer {
                duration_secs: 600,
                ..
            })
        ));
        // An English phrasing on a pt turn has no pt duration → defer (System-2).
        assert!(timer_reply("set a timer", Lang::PtBr).is_none());
        let r =
            timer_adjust_reply("tira um minuto do timer", &ctx_with(None, 1), Lang::PtBr).unwrap();
        assert_eq!(r.text, "Tirei um minuto do timer.");
        let mut two_ringing = ctx_with(None, 2);
        two_ringing.timers.ringing = 2;
        let r = timer_cancel_reply(Some("desliga o timer"), &two_ringing, Lang::PtBr).unwrap();
        assert_eq!(r.text, "Tudo bem, cancelei os timers.");
        let r = timer_query_reply(&ctx_with(None, 1), Lang::PtBr).unwrap();
        assert_eq!(r.text, "Faltam um minuto e 30 segundos.");
        let r = timer_query_reply(&ctx_with(None, 0), Lang::PtBr).unwrap();
        assert_eq!(r.text, "Você não tem nenhum timer ativo.");
        let r = stop_dismiss_reply(&ctx_with(None, 0), 2, Lang::PtBr).unwrap();
        assert_eq!(r.text, "Tudo bem.");
        assert!(spoken_clock_reply(Intent::Date, Lang::PtBr).starts_with("Hoje é "));
    }
}

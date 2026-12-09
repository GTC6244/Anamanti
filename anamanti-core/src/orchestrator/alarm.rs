//! The alarm fast path (issue #212): "snooze" / "stop" while an alarm rings.
//!
//! Runs right after the explicit memory-command check — a ringing alarm is the loudest
//! thing in the room — and **before** Home Assistant, System-1, memory recall and the
//! LLM. A sentence that isn't shaped like a snooze or a stop is rejected by pure string
//! code ([`match_alarm_utterance`]); one that is acts only when an alarm is actually
//! ringing (or, for a stop, snoozed on this display), so "stop" with nothing ringing
//! falls through to the other paths untouched.
//!
//! A **bare** stop ("stop", "turn it off") only reaches an alarm ringing on the display
//! being spoken to: said in the kitchen while the bedroom alarm rings, it means the
//! kitchen's timer, music or screen, so it falls through to System-1 / the LLM. A stop
//! that names the alarm ("stop the alarm", "I'm up", "desliga o despertador") reaches a
//! ringing alarm on any display, or this display's snoozed one.

use super::speech_out::{Delivery, FastReply};
use super::{Pipeline, TurnCtx};
use crate::lang::{phrases, Lang};
use crate::llm::DeviceAction;
use crate::wyoming::protocol::AlarmAction;

/// What an alarm utterance asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlarmIntent {
    /// Snooze, for this many minutes (`0` = the alarm's own snooze length).
    Snooze(u32),
    /// Turn it off. `names_alarm`: the words say it is the alarm ("stop the alarm",
    /// "I'm up") rather than a bare "stop" / "turn it off".
    Stop { names_alarm: bool },
}

impl Pipeline {
    /// Answer `transcript` as a snooze/stop of a ringing alarm when it is one; `None` to
    /// fall through.
    pub(crate) async fn run_alarm_fast_path(
        &self,
        ctx: &mut TurnCtx<'_>,
        transcript: &str,
    ) -> Option<(String, Delivery)> {
        let (intent, lang) = super::language::phrase_order(ctx)
            .into_iter()
            .find_map(|lang| match_alarm_utterance(lang, transcript).map(|i| (i, lang)))?;
        let action = match intent {
            AlarmIntent::Snooze(_) => AlarmAction::Snooze,
            AlarmIntent::Stop { .. } => AlarmAction::Stop,
        };
        let now = crate::timer::now_ms() as i64;
        let timers = self.settings.timers();
        let here = ctx.device_ctx.device_id.as_deref();
        // A bare "stop" belongs to the alarm only when it rings right here; otherwise it
        // is an ordinary stop (this display's timer, music, screen) — not ours.
        if intent == (AlarmIntent::Stop { names_alarm: false })
            && !timers.alarm_ringing_on(here, now)
        {
            return None;
        }
        let targets = timers.voice_alarm_targets(action, here, now);
        let first = targets.first()?; // nothing ringing: not ours
        self.phrase_matched(ctx, lang);
        let reply = match intent {
            AlarmIntent::Snooze(minutes) => {
                let shown = if minutes == 0 {
                    first.snooze_mins()
                } else {
                    minutes
                };
                FastReply::say(phrases::alarm_snoozed(lang, shown))
                    .with_action(DeviceAction::SnoozeAlarm { minutes })
            }
            AlarmIntent::Stop { .. } => {
                FastReply::say(phrases::alarm_stopped(lang)).with_action(DeviceAction::StopAlarm)
            }
        }
        .ending_session();
        log::info!("alarm fast path: {transcript:?} → {:?}", reply.action);
        ctx.timing.path = Some("alarm".to_string());
        let delivery = self.speak_fast_reply(ctx, &reply).await;
        Some((reply.text, delivery))
    }
}

/// Words that say a stop is about the alarm itself — its name, or waking up ("I'm up",
/// "acordei", "je suis réveillé") — per language. A stop with one of them may reach an
/// alarm on another display (see the module docs).
fn alarm_words(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::En => &["alarm", "alarms", "up", "awake"],
        Lang::PtBr => &[
            "alarme",
            "despertador",
            "acordei",
            "levantei",
            "acordado",
            "acordada",
        ],
        Lang::FrCa => &["alarme", "réveil", "réveillé", "réveillée", "debout"],
    }
}

/// Words that may fill a stop request around its verb, per language.
fn stop_words(lang: Lang) -> (&'static [&'static str], &'static [&'static str]) {
    // (verbs — at least one must be said, filler)
    match lang {
        Lang::En => (
            &[
                "stop", "off", "cancel", "dismiss", "silence", "quiet", "enough", "up", "awake",
            ],
            &[
                "turn", "the", "my", "that", "this", "it", "alarm", "alarms", "please", "ok",
                "okay", "now", "hey", "i", "m", "am", "im", "shut", "be", "you", "can", "thanks",
                "thank", "alright", "all", "right", "got", "yes", "yeah", "oh", "and", "just",
                "already",
            ],
        ),
        Lang::PtBr => (
            &[
                "para", "pare", "parar", "desliga", "desligar", "desligue", "chega", "acordei",
                "levantei", "acordado", "acordada", "cancela", "cancelar",
            ],
            &[
                "o",
                "a",
                "esse",
                "este",
                "isso",
                "alarme",
                "despertador",
                "por",
                "favor",
                "ok",
                "tá",
                "ta",
                "já",
                "ja",
                "eu",
                "pode",
                "agora",
                "obrigado",
                "obrigada",
                "tudo",
                "bem",
                "meu",
            ],
        ),
        Lang::FrCa => (
            &[
                "arrête",
                "arrêter",
                "arrêtez",
                "arrete",
                "éteins",
                "éteindre",
                "stop",
                "assez",
                "réveillé",
                "réveillée",
                "debout",
                "annule",
            ],
            &[
                "l",
                "le",
                "la",
                "alarme",
                "réveil",
                "je",
                "suis",
                "ok",
                "d",
                "accord",
                "merci",
                "s",
                "il",
                "te",
                "plaît",
                "plait",
                "c",
                "est",
                "bon",
                "ça",
                "ca",
                "maintenant",
            ],
        ),
    }
}

/// Whether `transcript` asks to snooze or stop an alarm, in `lang`. Pure string code:
/// - a snooze names it ("snooze", "soneca", "rappel"/"snooze") or asks for "N more
///   minutes"; a spoken length ("snooze for five minutes") is kept;
/// - a stop is made only of stop verbs and filler ("stop", "turn it off", "I'm up",
///   "okay okay, stop the alarm") — anything else ("stop the music", "turn off the
///   lights") is not ours. It records whether the words name the alarm
///   ([`alarm_words`]).
pub(crate) fn match_alarm_utterance(lang: Lang, transcript: &str) -> Option<AlarmIntent> {
    let lower = transcript.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }
    let snooze_word = match lang {
        Lang::En => words.iter().any(|w| w.starts_with("snooze")),
        Lang::PtBr => words
            .iter()
            .any(|w| matches!(*w, "soneca" | "adiar" | "adia" | "snooze")),
        Lang::FrCa => words
            .iter()
            .any(|w| matches!(*w, "snooze" | "rappel" | "répète" | "repete")),
    };
    let more_minutes = match lang {
        Lang::En => lower.contains("more minute"),
        Lang::PtBr => lower.contains("mais") && lower.contains("minuto"),
        Lang::FrCa => lower.contains("encore") && lower.contains("minute"),
    };
    if snooze_word || more_minutes {
        // "a few more minutes" carries no number: the alarm's own snooze.
        let vague = ["few", "couple", "pouco", "poucos", "quelques"]
            .iter()
            .any(|w| words.contains(w));
        let minutes = crate::system1::parse_duration_in(lang, transcript)
            .filter(|_| !vague)
            .map(|secs| (secs.div_ceil(60)) as u32)
            .filter(|m| (1..=crate::wyoming::protocol::alarm::MAX_SNOOZE_MINS).contains(m))
            .unwrap_or(0);
        return Some(AlarmIntent::Snooze(minutes));
    }
    let (verbs, filler) = stop_words(lang);
    let all_ours = words
        .iter()
        .all(|w| verbs.contains(w) || filler.contains(w));
    let has_verb = words.iter().any(|w| verbs.contains(w));
    let names_alarm = words.iter().any(|w| alarm_words(lang).contains(w));
    (all_ours && has_verb).then_some(AlarmIntent::Stop { names_alarm })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snooze_with_and_without_a_length() {
        assert_eq!(
            match_alarm_utterance(Lang::En, "snooze"),
            Some(AlarmIntent::Snooze(0))
        );
        assert_eq!(
            match_alarm_utterance(Lang::En, "Snooze for five minutes."),
            Some(AlarmIntent::Snooze(5))
        );
        assert_eq!(
            match_alarm_utterance(Lang::En, "give me ten more minutes"),
            Some(AlarmIntent::Snooze(10))
        );
        assert_eq!(
            match_alarm_utterance(Lang::En, "a few more minutes"),
            Some(AlarmIntent::Snooze(0))
        );
        assert_eq!(
            match_alarm_utterance(Lang::PtBr, "soneca"),
            Some(AlarmIntent::Snooze(0))
        );
        assert_eq!(
            match_alarm_utterance(Lang::FrCa, "encore cinq minutes"),
            Some(AlarmIntent::Snooze(5))
        );
    }

    #[test]
    fn stop_only_from_stop_words() {
        for s in ["stop", "turn it off", "okay stop", "be quiet"] {
            assert_eq!(
                match_alarm_utterance(Lang::En, s),
                Some(AlarmIntent::Stop { names_alarm: false }),
                "{s}"
            );
        }
        for s in [
            "Stop the alarm.",
            "okay okay I'm up",
            "I'm awake",
            "alarm off please",
        ] {
            assert_eq!(
                match_alarm_utterance(Lang::En, s),
                Some(AlarmIntent::Stop { names_alarm: true }),
                "{s}"
            );
        }
        for s in [
            "stop the music",
            "turn off the lights",
            "what time is it",
            "set an alarm for seven",
            "the alarm",
        ] {
            assert_eq!(match_alarm_utterance(Lang::En, s), None, "{s}");
        }
        assert_eq!(
            match_alarm_utterance(Lang::PtBr, "desliga o alarme"),
            Some(AlarmIntent::Stop { names_alarm: true })
        );
        assert_eq!(
            match_alarm_utterance(Lang::PtBr, "desliga"),
            Some(AlarmIntent::Stop { names_alarm: false })
        );
        assert_eq!(
            match_alarm_utterance(Lang::FrCa, "arrête l'alarme"),
            Some(AlarmIntent::Stop { names_alarm: true })
        );
        assert_eq!(
            match_alarm_utterance(Lang::FrCa, "arrête"),
            Some(AlarmIntent::Stop { names_alarm: false })
        );
    }
}

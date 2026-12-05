//! When a turn ends the conversation instead of reopening the mic
//! (`plans/EndConversationPlan.md`).
//!
//! After a reply the device normally listens again for a follow-up. These rules close
//! the mic instead when there is nothing left to say:
//! - [`is_filler_closer`]: a stock "Is there anything else I can help you with?" is
//!   dropped before it is spoken, and when it was the reply's last sentence the mic
//!   closes.
//! - [`is_dismissal`]: on a follow-up turn, "thanks" / "that's all" / "no" ends the
//!   conversation silently, without System-1 or the LLM.
//! - [`ends_conversation`]: a reply that carried out a request (a timer, music, a light)
//!   with every tool call succeeding — or one where the model called `end_conversation`
//!   — closes the mic. A failed tool call keeps it open so the user can try again.

use crate::lang::Lang;
use crate::llm::{ToolKind, ToolOutcome};

/// Lowercase, straight apostrophes, punctuation (and hyphens) to spaces, whitespace
/// collapsed — so "Is there anything else I can help you with?" and "is there anything
/// else i can help you with" compare equal.
fn normalize(text: &str) -> String {
    let lower = text.to_lowercase().replace(['’', '‘'], "'");
    let spaced: String = lower
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How a stock "anything else?" closer starts (normalized).
const CLOSER_STARTS: &[&str] = &[
    // English
    "is there anything else",
    "is there something else",
    "anything else",
    "anything more",
    "can i help with anything else",
    "can i help you with anything else",
    "can i do anything else",
    "is there anything more",
    "what else can i",
    "how else can i",
    "do you need anything else",
    "need anything else",
    "let me know if",
    "just let me know if",
    "feel free to",
    "if you need anything",
    "if there's anything else",
    "if there is anything else",
    "hope that helps",
    "hope this helps",
    "i hope that helps",
    "i hope this helps",
    "happy to help",
    "glad i could help",
    "i'm here if you need",
    // Brazilian Portuguese
    "mais alguma coisa",
    "algo mais",
    "posso ajudar em mais alguma coisa",
    "posso ajudar com mais alguma coisa",
    "posso te ajudar com mais alguma coisa",
    "posso te ajudar em mais alguma coisa",
    "precisa de mais alguma coisa",
    // Canadian French
    "autre chose",
    "y a t il autre chose",
    "puis je vous aider avec autre chose",
    "puis je vous aider à autre chose",
    "je peux vous aider avec autre chose",
    "avez vous besoin d'autre chose",
];

/// The only words that may follow a closer's start: help-offer filler, never content.
/// "Is there anything else you'd like to add to the list?" has "add" and "list", so it
/// is a real question and is kept.
const CLOSER_TAIL_WORDS: &[&str] = &[
    "i",
    "can",
    "could",
    "may",
    "help",
    "you",
    "with",
    "assist",
    "do",
    "for",
    "today",
    "else",
    "me",
    "to",
    "just",
    "let",
    "know",
    "need",
    "anything",
    "there",
    "is",
    "are",
    "any",
    "other",
    "questions",
    "question",
    "more",
    "that",
    "i'd",
    "be",
    "happy",
    "glad",
    "feel",
    "free",
    "ask",
    "if",
    "or",
    "the",
    "there's",
    "have",
    "now",
    "right",
    "at",
    "all",
    "a",
    "hand",
    "lend",
    "something",
    "posso",
    "ajudar",
    "te",
    "lhe",
    "com",
    "em",
    "mais",
    "alguma",
    "coisa",
    "hoje",
    "você",
    "voce",
    "precisa",
    "de",
    "algo",
    "je",
    "vous",
    "aider",
    "avec",
    "autre",
    "chose",
    "aujourd'hui",
    "y",
    "il",
    "t",
    "peux",
    "puis",
    "avez",
    "besoin",
    "d'autre",
    "pour",
];

/// Whether `sentence` is only a stock offer of more help ("Is there anything else I can
/// help you with?", "Let me know if you need anything else.", "Hope that helps!") — no
/// content, so it is dropped rather than spoken.
pub(crate) fn is_filler_closer(sentence: &str) -> bool {
    let s = normalize(sentence);
    if s.is_empty() || s.split(' ').count() > 14 {
        return false;
    }
    CLOSER_STARTS.iter().any(|start| {
        let Some(rest) = s.strip_prefix(start) else {
            return false;
        };
        (rest.is_empty() || rest.starts_with(' '))
            && rest
                .split_whitespace()
                .all(|w| CLOSER_TAIL_WORDS.contains(&w))
    })
}

/// Short replies that mean "I'm done" (normalized), by language.
const DISMISSALS: &[(Lang, &[&str])] = &[
    (
        Lang::En,
        &[
            "thanks",
            "thank you",
            "thanks a lot",
            "thanks so much",
            "thank you so much",
            "thank you very much",
            "no thanks",
            "no thank you",
            "that's all",
            "that's it",
            "that is all",
            "that'll be all",
            "that's everything",
            "nothing",
            "nothing else",
            "no",
            "nope",
            "no that's all",
            "no that's it",
            "i'm good",
            "i'm all set",
            "all set",
            "i'm done",
            "we're done",
            "never mind",
            "nevermind",
            "goodbye",
            "bye",
            "bye bye",
            "good night",
            "goodnight",
        ],
    ),
    (
        Lang::PtBr,
        &[
            "obrigado",
            "obrigada",
            "muito obrigado",
            "muito obrigada",
            "valeu",
            "não obrigado",
            "não obrigada",
            "só isso",
            "é só isso",
            "nada",
            "nada mais",
            "não",
            "tchau",
            "boa noite",
            "deixa pra lá",
        ],
    ),
    (
        Lang::FrCa,
        &[
            "merci",
            "merci beaucoup",
            "non merci",
            "c'est tout",
            "rien",
            "non",
            "au revoir",
            "bonne nuit",
            "laisse faire",
        ],
    ),
];

/// Leading words that don't change a dismissal ("okay, thanks", "great, that's all").
const DISMISSAL_LEADS: &[&str] = &[
    "ok",
    "okay",
    "cool",
    "great",
    "perfect",
    "awesome",
    "alright",
    "all right",
    "oh",
    "ah",
    "um",
    "uh",
    "no",
    "ótimo",
    "beleza",
    "tá",
    "parfait",
    "super",
    "d'accord",
];

/// The language of `transcript` if it is only a "that's all" reply ("thanks", "no",
/// "that's all", "okay, thank you"); `None` for anything carrying a request. Trailing
/// "thanks"/"thank you" after a dismissal is allowed ("that's all, thanks").
pub(crate) fn is_dismissal(transcript: &str) -> Option<Lang> {
    let mut s = normalize(transcript);
    // Strip leading filler words, one at a time.
    loop {
        let before = s.len();
        for lead in DISMISSAL_LEADS {
            if let Some(rest) = s.strip_prefix(lead).and_then(|r| r.strip_prefix(' ')) {
                s = rest.to_string();
            }
        }
        if s.len() == before {
            break;
        }
    }
    for tail in [" thanks", " thank you", " obrigado", " obrigada", " merci"] {
        if let Some(head) = s.strip_suffix(tail) {
            if DISMISSALS.iter().any(|(_, list)| list.contains(&head)) {
                s = head.to_string();
                break;
            }
        }
    }
    DISMISSALS
        .iter()
        .find(|(_, list)| list.contains(&s.as_str()))
        .map(|(lang, _)| *lang)
}

/// Why a System-2 reply ends the conversation (no follow-up listen), or `None` to keep
/// listening:
/// - the model called `end_conversation`;
/// - the last sentence was a dropped filler closer (`dropped_closer`);
/// - with `end_after_task`, a task tool ran, every tool call succeeded, and the spoken
///   reply doesn't ask anything back.
///
/// A failed tool call always keeps the mic open (unless the model ended the
/// conversation), so "I couldn't find that on Spotify" can be answered with a retry.
pub(crate) fn ends_conversation(
    outcomes: &[ToolOutcome],
    spoken: &str,
    dropped_closer: bool,
    end_after_task: bool,
) -> Option<&'static str> {
    if outcomes.iter().any(|o| o.kind == ToolKind::EndConversation) {
        return Some("the model ended the conversation");
    }
    if dropped_closer {
        return Some("the reply ended with a stock offer of more help");
    }
    let task_done = outcomes.iter().any(|o| o.kind == ToolKind::Task && o.ok);
    let any_failed = outcomes.iter().any(|o| !o.ok);
    if end_after_task && task_done && !any_failed && !super::speech_out::reply_is_question(spoken) {
        return Some("the request was carried out");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_closers_are_filler() {
        for s in [
            "Is there anything else I can help you with?",
            "Is there anything else I can help you with today?",
            "Anything else?",
            "Is there anything else?",
            "Let me know if you need anything else.",
            "Let me know if you have any other questions!",
            "What else can I do for you?",
            "How else can I help?",
            "Can I help you with anything else?",
            "Hope that helps!",
            "Feel free to ask if you need anything else.",
            "Posso ajudar em mais alguma coisa?",
            "Mais alguma coisa?",
            "Puis-je vous aider avec autre chose?",
            "Is there anything else I can help you with?”",
        ] {
            assert!(is_filler_closer(s), "{s:?} should be filler");
        }
    }

    #[test]
    fn real_questions_and_content_are_kept() {
        for s in [
            "Is there anything else you'd like to add to the shopping list?",
            "Let me know if you'd like me to set a timer for the pasta.",
            "Anything else on the pizza, like olives?",
            "The timer is set for ten minutes.",
            "Would you like the recipe for that?",
            "It's 72 degrees and sunny.",
            "",
        ] {
            assert!(!is_filler_closer(s), "{s:?} should be kept");
        }
    }

    #[test]
    fn dismissals_are_recognised_with_their_language() {
        for s in [
            "Thanks.",
            "thank you",
            "Okay, thanks!",
            "That's all, thanks.",
            "No.",
            "Nope",
            "I'm good",
            "Never mind",
            "Goodbye!",
            "great, that's it",
        ] {
            assert_eq!(is_dismissal(s), Some(Lang::En), "{s:?}");
        }
        assert_eq!(is_dismissal("Obrigado!"), Some(Lang::PtBr));
        assert_eq!(is_dismissal("Merci beaucoup"), Some(Lang::FrCa));
    }

    #[test]
    fn requests_are_not_dismissals() {
        for s in [
            "thanks, and set a timer for five minutes",
            "no, I meant the kitchen lights",
            "stop",
            "cancel",
            "what's the weather",
            "nothing on the calendar today?",
            "",
        ] {
            assert_eq!(is_dismissal(s), None, "{s:?}");
        }
    }

    fn outcome(tool: &str, kind: ToolKind, ok: bool) -> ToolOutcome {
        ToolOutcome {
            tool: tool.into(),
            kind,
            ok,
        }
    }

    #[test]
    fn a_successful_task_ends_the_conversation() {
        let set = [outcome("set_timer", ToolKind::Task, true)];
        assert!(ends_conversation(&set, "Timer set for ten minutes.", false, true).is_some());
        // Switched off in config, or the reply asks something back: keep listening.
        assert!(ends_conversation(&set, "Timer set.", false, false).is_none());
        assert!(ends_conversation(&set, "Timer set. Want a second one?", false, true).is_none());
    }

    #[test]
    fn a_failed_tool_keeps_listening() {
        let failed = [
            outcome("spotify_control", ToolKind::Task, false),
            outcome("set_timer", ToolKind::Task, true),
        ];
        assert!(ends_conversation(&failed, "I couldn't find that song.", false, true).is_none());
        let lookup_failed = [outcome("weather_lookup", ToolKind::Info, false)];
        assert!(ends_conversation(&lookup_failed, "Sorry.", false, true).is_none());
    }

    #[test]
    fn lookups_keep_listening_unless_ended_or_closed_with_filler() {
        let info = [outcome("weather_lookup", ToolKind::Info, true)];
        assert!(ends_conversation(&info, "It's sunny.", false, true).is_none());
        assert!(ends_conversation(&info, "It's sunny.", true, true).is_some());
        let ended = [
            outcome("weather_lookup", ToolKind::Info, true),
            outcome("end_conversation", ToolKind::EndConversation, true),
        ];
        assert!(ends_conversation(&ended, "It's sunny.", false, false).is_some());
        assert!(ends_conversation(&[], "Sure.", false, true).is_none());
    }
}

//! Text language identification over the enabled languages (`whatlang`, pure Rust).
//!
//! Only consulted when the STT engine reports no language (Wyoming servers that don't
//! send one), and for the first-reply-sentence voice check. Short text is unreliable
//! for any text-based detector, so anything under [`MIN_WORDS`] words is "unknown"
//! rather than a guess.

use super::Lang;

/// Fewer words than this and text ID declines (one- and two-word utterances like
/// "stop" / "para" are exactly where trigram detectors flip).
pub const MIN_WORDS: usize = 3;

/// The minimum `whatlang` confidence (0–1: how far the winner leads the runner-up)
/// needed to switch **away from the household default**. Detection is asymmetric on
/// purpose: `whatlang` picks the right language on short commands but reports a low
/// lead for many plain English sentences ("set a timer for ten minutes" ≈ 0.07), while
/// Portuguese text scores ≈ 1.0. So the default language is accepted on any lead, and a
/// non-default one needs a clear lead — a weak call never moves an English turn to
/// Portuguese (the "English must not regress" gate).
pub const MIN_CONFIDENCE: f64 = 0.5;

fn to_whatlang(l: Lang) -> whatlang::Lang {
    match l {
        Lang::En => whatlang::Lang::Eng,
        Lang::PtBr => whatlang::Lang::Por,
        Lang::FrCa => whatlang::Lang::Fra,
    }
}

fn from_whatlang(l: whatlang::Lang) -> Option<Lang> {
    match l {
        whatlang::Lang::Eng => Some(Lang::En),
        whatlang::Lang::Por => Some(Lang::PtBr),
        whatlang::Lang::Fra => Some(Lang::FrCa),
        _ => None,
    }
}

/// Detect which of `allowed` languages `text` is in, with the detector's confidence.
/// `None` when fewer than two languages are allowed, the text is shorter than
/// [`MIN_WORDS`] words, or a non-`default` winner leads by less than
/// [`MIN_CONFIDENCE`].
pub fn detect_text(text: &str, allowed: &[Lang], default: Lang) -> Option<(Lang, f64)> {
    if allowed.len() < 2 || word_count(text) < MIN_WORDS {
        return None;
    }
    let detector =
        whatlang::Detector::with_allowlist(allowed.iter().copied().map(to_whatlang).collect());
    let info = detector.detect(text)?;
    let lang = from_whatlang(info.lang())?;
    if lang != default && info.confidence() < MIN_CONFIDENCE {
        return None;
    }
    Some((lang, info.confidence()))
}

/// The number of words in `text` (whitespace-separated runs containing a letter).
pub fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphabetic))
        .count()
}

/// Each language's name, as spoken in any supported language.
const LANGUAGE_NAMES: &[(Lang, &[&str])] = &[
    (Lang::En, &["english", "inglês", "ingles", "anglais"]),
    (
        Lang::PtBr,
        &["portuguese", "português", "portugues", "portugais"],
    ),
    (
        Lang::FrCa,
        &["french", "francês", "frances", "français", "francais"],
    ),
];

/// Words that may accompany a language name in a bare language request ("in English",
/// "em português", "English please", "speak French").
const REQUEST_FILLER: &[&str] = &[
    "in", "em", "en", "please", "speak", "talk", "fala", "falar", "parle", "parler", "jarvis",
];

/// A short utterance that is nothing but a request for a language ("English", "in
/// English", "em português", "en français") → that language, when it is enabled. The
/// one way a very short follow-up switches away from the conversation's language.
/// Any other word ("French fries") makes it not a request.
pub fn requested_language(text: &str, allowed: &[Lang]) -> Option<Lang> {
    if allowed.len() < 2 {
        return None;
    }
    let lower = text.to_lowercase();
    let mut named = None;
    for w in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if let Some((lang, _)) = LANGUAGE_NAMES.iter().find(|(_, n)| n.contains(&w)) {
            if named.is_some_and(|l| l != *lang) {
                return None;
            }
            named = Some(*lang);
        } else if !REQUEST_FILLER.contains(&w) {
            return None;
        }
    }
    named.filter(|l| allowed.contains(l))
}

/// High-frequency **function words** of each language — what a transcript is actually
/// made of, independent of names and borrowed words. Words that exist in both languages
/// are excluded ("a", "me", "do", "as", "no", "um", "os", "com", "se"…), so a hit is
/// evidence for exactly one language.
const FUNCTION_WORDS: &[(Lang, &[&str])] = &[
    (
        Lang::En,
        &[
            "the", "is", "are", "was", "were", "what", "what's", "whats", "how", "does", "you",
            "your", "i", "i'm", "my", "in", "on", "of", "to", "and", "for", "with", "it", "it's",
            "this", "that", "that's", "can", "about", "please", "there", "when", "where", "who",
            "why", "will", "would", "could", "should", "from", "at", "an", "be", "have", "has",
            "we", "our", "they", "their", "tell", "say", "much", "many", "any", "some", "if", "or",
            "not", "don't", "did", "today", "tomorrow", "set", "turn", "off",
        ],
    ),
    (
        Lang::PtBr,
        &[
            "o", "de", "da", "dos", "das", "que", "é", "em", "na", "nos", "nas", "uma", "para",
            "pra", "não", "nao", "por", "eu", "você", "voce", "como", "meu", "minha", "qual",
            "quem", "onde", "quando", "porque", "isso", "esse", "essa", "está", "esta", "tá",
            "são", "ao", "à", "mais", "muito", "também", "tambem", "foi", "ser", "tem", "hoje",
            "amanhã", "amanha", "agora", "quanto", "quantos", "sobre", "seu", "sua", "ela", "ele",
            "nós", "gente",
        ],
    ),
    (
        Lang::FrCa,
        &[
            "je",
            "tu",
            "vous",
            "nous",
            "ils",
            "elles",
            "il",
            "elle",
            "est",
            "sont",
            "suis",
            "êtes",
            "etes",
            "quoi",
            "quel",
            "quelle",
            "quels",
            "pourquoi",
            "parce",
            "avec",
            "pour",
            "dans",
            "sur",
            "sous",
            "aussi",
            "très",
            "tres",
            "être",
            "etre",
            "avoir",
            "fait",
            "faire",
            "aujourd",
            "demain",
            "maintenant",
            "combien",
            "mon",
            "ma",
            "mes",
            "ton",
            "ta",
            "tes",
            "son",
            "sa",
            "ses",
            "notre",
            "votre",
            "leur",
            "qui",
            "ne",
            "pas",
            "rien",
            "cette",
            "ces",
            "cet",
            "une",
            "des",
            "du",
            "au",
            "aux",
            "le",
            "les",
            "ce",
            "la",
            "quelques",
            "quand",
            "comment",
            "vais",
            "peux",
            "peut",
            "dis",
            "dire",
        ],
    ),
];

/// A decisive verdict from [`FUNCTION_WORDS`]: the language whose function words make up
/// the transcript, when the count is lopsided — the winner has ≥ 2 and the other none,
/// or ≥ 3 and three times the other's. `None` when it's close or there are too few.
///
/// This is the cross-check on an STT engine's language label: measured live, ElevenLabs
/// labelled the English question "How do you say good morning in Portuguese?" as
/// Portuguese; its words (how/you/in) settle it as English.
pub fn function_word_language(text: &str, allowed: &[Lang]) -> Option<Lang> {
    if allowed.len() < 2 {
        return None;
    }
    let lower = text.to_lowercase().replace('\u{2019}', "'");
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|w| w.trim_matches('\''))
        .filter(|w| !w.is_empty())
        .collect();
    let mut counts: Vec<(Lang, usize)> = FUNCTION_WORDS
        .iter()
        .filter(|(l, _)| allowed.contains(l))
        .map(|(l, set)| (*l, words.iter().filter(|w| set.contains(w)).count()))
        .collect();
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let (winner, top) = *counts.first()?;
    let runner = counts.get(1).map_or(0, |c| c.1);
    let decisive = (top >= 2 && runner == 0) || (top >= 3 && top >= 3 * runner);
    decisive.then_some(winner)
}

/// Whole-utterance short phrases that are unmistakably one language. A one- or
/// two-word command carries too little audio for an STT engine to tell the language
/// reliably (whisper.cpp labels a lone "para" — *stop* — as English), so an exact match
/// here decides the turn's language ahead of the engine's label. The lists are
/// **disjoint**: no entry is a word of the other language (British "oi" is left out),
/// so an English utterance can never be moved to Portuguese by this table.
const SHORT_PHRASES: &[(Lang, &[&str])] = &[
    (
        Lang::PtBr,
        &[
            "para",
            "pare",
            "parar",
            "chega",
            "cancela",
            "cancelar",
            "obrigado",
            "obrigada",
            "muito obrigado",
            "muito obrigada",
            "valeu",
            "tchau",
            "até logo",
            "ate logo",
            "sim",
            "não",
            "nao",
            "olá",
            "ola",
            "bom dia",
            "boa tarde",
            "boa noite",
            "de nada",
            "por favor",
            "deixa pra lá",
            "deixa pra la",
            "deixa",
            "esquece",
            "mais nada",
            "só isso",
            "so isso",
            "é só isso",
            "e so isso",
            "tudo bem",
            "beleza",
            "pode parar",
            "próxima",
            "proxima",
            "próximo",
            "proximo",
            "continua",
            "continuar",
            "pausa",
            "desliga",
            "liga",
            "silêncio",
            "silencio",
            "que horas são",
            "que horas sao",
        ],
    ),
    (
        Lang::En,
        &[
            "stop",
            "cancel",
            "thanks",
            "thank you",
            "thanks a lot",
            "goodbye",
            "bye",
            "yes",
            "nope",
            "hello",
            "never mind",
            "nevermind",
            "that's all",
            "thats all",
            "nothing else",
            "pause",
            "resume",
            "next",
            "good morning",
            "good night",
            "what time is it",
        ],
    ),
    (
        Lang::FrCa,
        &[
            "arrête",
            "arrete",
            "arrêter",
            "arreter",
            "annule",
            "annuler",
            "merci",
            "merci beaucoup",
            "au revoir",
            "salut",
            "oui",
            "non",
            "allô",
            "allo",
            "bonjour",
            "bonne journée",
            "bonne journee",
            "bonne nuit",
            "bonsoir",
            "de rien",
            "s'il te plaît",
            "s'il te plait",
            "s'il vous plaît",
            "s'il vous plait",
            "laisse tomber",
            "laisse faire",
            "c'est tout",
            "rien d'autre",
            "continuer",
            "suivant",
            "prochain",
            "prochaine",
            "allume",
            "éteins",
            "eteins",
            "ferme",
            "quelle heure est il",
        ],
    ),
];

/// An exact whole-utterance match in [`SHORT_PHRASES`] for an enabled language
/// (case-, punctuation- and surrounding-filler-insensitive).
pub fn short_phrase(text: &str, allowed: &[Lang]) -> Option<Lang> {
    if allowed.len() < 2 {
        return None;
    }
    let norm: String = text
        .to_lowercase()
        .replace('\u{2019}', "'")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let norm = norm.split_whitespace().collect::<Vec<_>>().join(" ");
    let norm = norm
        .trim_end_matches(" jarvis")
        .trim_start_matches("jarvis ");
    SHORT_PHRASES
        .iter()
        .find(|(l, phrases)| allowed.contains(l) && phrases.contains(&norm))
        .map(|(l, _)| *l)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: &[Lang] = &[Lang::En, Lang::PtBr];
    const ALL: &[Lang] = &[Lang::En, Lang::PtBr, Lang::FrCa];

    // `whatlang`'s trigram confidence for a short English sentence falls once a third
    // language shares the allowlist, so `detect_text` is exercised pairwise against the
    // default (English). In the live resolver a weak call declines to the `default`
    // tie-break, which is English, so this never misroutes an English turn.
    const EN_PT: &[Lang] = &[Lang::En, Lang::PtBr];
    const EN_FR: &[Lang] = &[Lang::En, Lang::FrCa];

    #[test]
    fn detects_full_sentences_in_either_language() {
        for s in [
            "tell me a short joke about cats",
            "what is the weather like tomorrow",
            "remember that my favorite color is blue",
            "Sure! Here's one: why did the cat sit on the computer?",
            "set a timer for ten minutes",
            "Hey Jarvis what is a samba",
        ] {
            assert_eq!(
                detect_text(s, EN_PT, Lang::En).map(|d| d.0),
                Some(Lang::En),
                "{s}"
            );
            // With French in the mix `whatlang` may decline on weak English (→ the
            // resolver's English default), but the MIN_CONFIDENCE gate guarantees it is
            // never confidently mis-read as French.
            assert!(
                matches!(
                    detect_text(s, EN_FR, Lang::En).map(|d| d.0),
                    None | Some(Lang::En)
                ),
                "{s}"
            );
        }
        for s in [
            "me conta uma piada curta sobre gatos",
            "qual é a previsão do tempo para amanhã",
            "lembra que a minha cor favorita é azul",
            "Claro! Aqui vai uma: por que o gato sentou no computador?",
            "o que é o Super Bowl",
        ] {
            assert_eq!(
                detect_text(s, EN_PT, Lang::En).map(|d| d.0),
                Some(Lang::PtBr),
                "{s}"
            );
        }
        for s in [
            "raconte-moi une courte blague sur les chats",
            "quelle est la météo pour demain",
            "rappelle-toi que ma couleur préférée est le bleu",
            "peux-tu me dire quelle heure il est maintenant",
        ] {
            assert_eq!(
                detect_text(s, EN_FR, Lang::En).map(|d| d.0),
                Some(Lang::FrCa),
                "{s}"
            );
        }
    }

    #[test]
    fn three_way_never_cross_detects_the_two_romance_languages() {
        // The real production allowlist is all three, which puts Portuguese and French —
        // the two Romance languages — in the same allowlist. `detect_text` may decline
        // (→ the resolver's tie-breaks), but it must never confidently read one as the
        // other, which would answer in the wrong language with the wrong voice.
        for s in [
            "me conta uma piada curta sobre gatos",
            "qual é a previsão do tempo para amanhã",
            "lembra que a minha cor favorita é azul",
            "o que é o Super Bowl",
        ] {
            assert_ne!(
                detect_text(s, ALL, Lang::En).map(|d| d.0),
                Some(Lang::FrCa),
                "pt read as fr: {s}"
            );
        }
        for s in [
            "raconte-moi une courte blague sur les chats",
            "quelle est la météo pour demain",
            "rappelle-toi que ma couleur préférée est le bleu",
            "peux-tu me dire quelle heure il est maintenant",
        ] {
            assert_ne!(
                detect_text(s, ALL, Lang::En).map(|d| d.0),
                Some(Lang::PtBr),
                "fr read as pt: {s}"
            );
        }
    }

    #[test]
    fn function_words_are_disjoint_and_decide_lopsided_transcripts() {
        // Every language's function words must be disjoint from every other's, so a hit
        // is evidence for exactly one language.
        for (i, (li, a)) in FUNCTION_WORDS.iter().enumerate() {
            for (lj, b) in FUNCTION_WORDS.iter().skip(i + 1) {
                for w in *a {
                    assert!(!b.contains(w), "{w} is in both {li} and {lj} lists");
                }
            }
        }
        let fw = |s| function_word_language(s, BOTH);
        // The live miss: English audio the engine labelled Portuguese.
        assert_eq!(
            fw("How do you say \"good morning\" in Portuguese?"),
            Some(Lang::En)
        );
        assert_eq!(fw("what is the capital of australia"), Some(Lang::En));
        assert_eq!(fw("Como se diz bom dia em inglês?"), Some(Lang::PtBr));
        assert_eq!(fw("o que é o Super Bowl"), Some(Lang::PtBr));
        let fw3 = |s| function_word_language(s, ALL);
        assert_eq!(fw3("comment dis-tu bonjour en anglais"), Some(Lang::FrCa));
        assert_eq!(fw3("quelle est la capitale de la France"), Some(Lang::FrCa));
        assert_eq!(
            fw("Responde em inglês, qual é a capital do Brasil?"),
            Some(Lang::PtBr)
        );
        // Names and borrowed words alone are not decisive.
        assert_eq!(fw("play Garota de Ipanema by Tom Jobim"), None);
        assert_eq!(fw("Samsung TV"), None);
        assert_eq!(
            function_word_language("what is the capital", &[Lang::En]),
            None
        );
    }

    #[test]
    fn short_phrases_are_disjoint_and_exact() {
        for (i, (li, a)) in SHORT_PHRASES.iter().enumerate() {
            for (lj, b) in SHORT_PHRASES.iter().skip(i + 1) {
                for p in *a {
                    assert!(!b.contains(p), "{p} is in both {li} and {lj} lists");
                }
            }
        }
        assert_eq!(short_phrase("Para.", BOTH), Some(Lang::PtBr));
        assert_eq!(short_phrase("Obrigado!", BOTH), Some(Lang::PtBr));
        assert_eq!(short_phrase("deixa pra lá", BOTH), Some(Lang::PtBr));
        assert_eq!(short_phrase("Stop.", BOTH), Some(Lang::En));
        assert_eq!(short_phrase("Thank you, Jarvis", BOTH), Some(Lang::En));
        assert_eq!(short_phrase("Merci!", ALL), Some(Lang::FrCa));
        assert_eq!(short_phrase("Arrête.", ALL), Some(Lang::FrCa));
        assert_eq!(short_phrase("quelle heure est-il?", ALL), Some(Lang::FrCa));
        // Only whole utterances; and never in single-language mode.
        assert_eq!(short_phrase("para o timer", BOTH), None);
        assert_eq!(short_phrase("stop the music", BOTH), None);
        assert_eq!(short_phrase("para", &[Lang::En]), None);
    }

    #[test]
    fn requested_language_is_only_a_bare_language_request() {
        assert_eq!(requested_language("English.", ALL), Some(Lang::En));
        assert_eq!(requested_language("In English", ALL), Some(Lang::En));
        assert_eq!(requested_language("em português", ALL), Some(Lang::PtBr));
        assert_eq!(requested_language("en français", ALL), Some(Lang::FrCa));
        // Another word, two languages, a disabled language, or single-language mode: no.
        assert_eq!(requested_language("French fries", ALL), None);
        assert_eq!(requested_language("English Portuguese", ALL), None);
        assert_eq!(requested_language("French", BOTH), None);
        assert_eq!(requested_language("English", &[Lang::En]), None);
        assert_eq!(requested_language("ok", ALL), None);
    }

    #[test]
    fn declines_short_text_and_single_language() {
        assert_eq!(detect_text("stop", BOTH, Lang::En), None);
        assert_eq!(detect_text("que horas", BOTH, Lang::En), None);
        assert_eq!(
            detect_text("tell me a joke please", &[Lang::En], Lang::En),
            None
        );
    }
}

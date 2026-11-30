//! What a household types as its wake word, and the text the trainer derives from
//! it: a quality check, near-misses (what should *not* wake it), lines to read aloud
//! while recording, and everyday sentences for generic negatives.

use serde::Serialize;

/// The longest phrase accepted (words). Longer is slow to say and to synthesize.
const MAX_WORDS: usize = 5;

/// Words common enough in conversation that a phrase made only of them would wake
/// the house all day.
const COMMON: &[&str] = &[
    "hey", "hi", "hello", "ok", "okay", "yes", "no", "what", "the", "a", "you", "please", "stop",
    "go", "computer", "home", "house", "help", "thanks", "listen", "wake", "up",
];

/// Lead words people swap without noticing.
const LEADS: &[&str] = &["hey", "hi", "okay", "ok", "oh", "hello", "so"];

/// Leads that sound alike when said quickly. Swapping one for another is still the
/// wake word, so it must never be trained as a negative ("ok Brutus", or "oh
/// Brutus" for a quick "okay Brutus").
const SAME_LEADS: &[&[&str]] = &[&["okay", "ok", "oh"], &["hey", "hay", "hi"]];

fn same_lead(a: &str, b: &str) -> bool {
    a == b || SAME_LEADS.iter().any(|g| g.contains(&a) && g.contains(&b))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PhraseCheck {
    /// The phrase as it will be shown and synthesized ("Okay Brutus").
    pub phrase: String,
    /// File-safe id stem ("okay_brutus").
    pub slug: String,
    pub syllables: usize,
    /// False when the phrase can't be used at all (empty, too long, no letters).
    pub ok: bool,
    /// Plain-language advice; the family may go ahead anyway.
    pub warnings: Vec<String>,
    pub near_misses: Vec<String>,
    pub read_aloud: Vec<String>,
}

/// Tidy what was typed: trim, collapse spaces, drop punctuation other than
/// apostrophes, and capitalize each word.
pub fn normalize(phrase: &str) -> String {
    phrase
        .split_whitespace()
        .map(|w| {
            let w: String = w
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '\'')
                .collect();
            let mut cs = w.chars();
            match cs.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &cs.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn slug(phrase: &str) -> String {
    let s: String = normalize(phrase)
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() {
        "wake_word".into()
    } else {
        s
    }
}

/// A spelling-based syllable count: vowel groups, minus a silent final `e`, plus
/// `-le` endings. Good to ±1, which is all the advice needs.
pub fn estimate_syllables(word: &str) -> usize {
    let w: Vec<char> = word
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphabetic())
        .collect();
    if w.is_empty() {
        return 0;
    }
    let vowel = |c: char| "aeiouy".contains(c);
    let mut count = 0;
    let mut prev = false;
    for &c in &w {
        let v = vowel(c);
        if v && !prev {
            count += 1;
        }
        prev = v;
    }
    let n = w.len();
    if n > 2 && w[n - 1] == 'e' && !vowel(w[n - 2]) {
        let le = w[n - 2] == 'l' && n > 3 && !vowel(w[n - 3]);
        if !le {
            count -= 1;
        }
    }
    // "okay" is o-kay; the y after a vowel is part of that vowel.
    count.max(1)
}

pub fn check_phrase(raw: &str) -> PhraseCheck {
    let phrase = normalize(raw);
    let words: Vec<String> = phrase
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let syllables: usize = words.iter().map(|w| estimate_syllables(w)).sum();
    let mut warnings = Vec::new();
    let mut ok = true;
    if words.is_empty() || !phrase.chars().any(char::is_alphabetic) {
        ok = false;
        warnings.push("Type the words you want to say to wake it up.".into());
    } else if words.len() > MAX_WORDS {
        ok = false;
        warnings.push(format!("Keep it to {MAX_WORDS} words or fewer."));
    } else {
        if syllables < 3 {
            warnings.push(
                "Short wake words wake up by mistake more often. Three or more syllables work best."
                    .into(),
            );
        }
        if words.iter().all(|w| COMMON.contains(&w.as_str())) {
            warnings.push(
                "These words come up a lot in normal talk, so it may wake up by itself. Try adding a name."
                    .into(),
            );
        }
        if words.len() == 1 && syllables < 4 {
            warnings.push("A single word is easy to say by accident. Try two words, like \"Hey\" plus a name.".into());
        }
        if phrase.chars().any(|c| c.is_ascii_digit()) {
            warnings
                .push("Spell numbers out as words so they're said the same way every time.".into());
        }
    }
    let near = if ok { near_misses(&phrase) } else { Vec::new() };
    let read = if ok {
        read_aloud_lines(&phrase, &near)
    } else {
        Vec::new()
    };
    PhraseCheck {
        slug: slug(&phrase),
        phrase,
        syllables,
        ok,
        warnings,
        near_misses: near,
        read_aloud: read,
    }
}

/// Phrases that sound like the wake word but aren't: what the classifier must learn
/// to ignore. Built by rule from the phrase itself.
pub fn near_misses(phrase: &str) -> Vec<String> {
    let words: Vec<String> = phrase.split_whitespace().map(str::to_lowercase).collect();
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: String| {
        let s = s.trim().to_string();
        if !s.is_empty() && s != phrase.to_lowercase() && !out.contains(&s) {
            out.push(s);
        }
    };
    let Some(last) = words.last().cloned() else {
        return Vec::new();
    };
    let lead = &words[..words.len() - 1];

    // Each word on its own, and the phrase with its lead swapped or missing.
    if words.len() > 1 {
        for w in &words {
            add(w.clone());
        }
        let first = lead.first().map(String::as_str).unwrap_or("");
        for l in LEADS {
            if !same_lead(first, l) {
                add(format!("{l} {last}"));
            }
        }
    }
    // "okay, but…": a lead followed by an everyday word that shares the last word's
    // opening sound.
    let onset: String = last
        .chars()
        .take_while(|c| !"aeiouy".contains(*c))
        .collect();
    let lead_text = lead.join(" ");
    for filler in fillers_for(&onset) {
        add(format!("{lead_text} {filler}"));
    }
    // Edits of the last word: other opening sounds, other vowels, cut short.
    for alt in last_word_variants(&last) {
        add(if lead_text.is_empty() {
            alt
        } else {
            format!("{lead_text} {alt}")
        });
    }
    out.truncate(40);
    out
}

/// Everyday words starting with (roughly) the same sound.
fn fillers_for(onset: &str) -> Vec<&'static str> {
    let first = onset.chars().next().unwrap_or('_');
    let mut v: Vec<&'static str> = match first {
        'b' | 'p' => vec![
            "but",
            "but it's",
            "but I",
            "bring it",
            "put it",
            "brew this",
            "because",
        ],
        't' | 'd' => vec!["too", "to do", "true", "tell us", "did you", "do this"],
        'k' | 'c' | 'g' => vec!["cool", "could you", "get it", "good", "come here"],
        's' | 'z' => vec!["so", "see you", "sure", "sounds good", "stop it"],
        'm' | 'n' => vec!["maybe", "now", "no thanks", "make it", "never mind"],
        'f' | 'v' => vec!["fine", "for us", "very good", "find it"],
        'l' | 'r' => vec!["let's go", "really", "right", "look at this"],
        'j' | 'h' | 'w' => vec!["just", "how about", "what's this", "who is it"],
        _ => vec!["and", "anyway", "already", "alright"],
    };
    v.extend(["so", "then", "thanks"]);
    v
}

fn last_word_variants(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let split = chars
        .iter()
        .position(|c| "aeiouy".contains(*c))
        .unwrap_or(0);
    let onset: String = chars[..split].iter().collect();
    let rest: String = chars[split..].iter().collect();
    let mut v = Vec::new();
    // Swap the opening consonants for a close sound.
    let swaps: &[&str] = match onset.as_str() {
        "b" => &["p", "d", "bl"],
        "br" => &["tr", "dr", "pr", "b"],
        "p" => &["b", "t"],
        "d" => &["t", "b", "g"],
        "t" => &["d", "k"],
        "k" | "c" => &["g", "t"],
        "j" => &["ch", "y"],
        "m" => &["n", "b"],
        "n" => &["m", "l"],
        "s" => &["sh", "z"],
        "" => &["h", "w"],
        _ => &["b", "t", "m"],
    };
    for s in swaps {
        v.push(format!("{s}{rest}"));
    }
    // A different first vowel.
    if let Some(vpos) = rest.find(|c: char| "aeiou".contains(c)) {
        for alt in ["a", "e", "i", "o"] {
            if !rest[vpos..].starts_with(alt) {
                let mut r = rest.clone();
                r.replace_range(vpos..vpos + 1, alt);
                v.push(format!("{onset}{r}"));
                break;
            }
        }
    }
    // Cut short after the first syllable, and with an extra sound on the end.
    if let Some(end) = rest.find(|c: char| !"aeiouy".contains(c)) {
        let first_syllable = format!("{onset}{}", &rest[..=end.min(rest.len() - 1)]);
        if first_syllable.len() < word.len() {
            v.push(first_syllable.clone());
            v.push(format!("{first_syllable}e"));
        }
    }
    v.push(format!("{word}es"));
    v
}

/// Sentences to read aloud while recording "other speech", each carrying a
/// near-miss so the family's own voices teach what not to wake on. Words of the
/// wake phrase keep its capitalization (a name stays a name).
pub fn read_aloud_lines(phrase: &str, near: &[String]) -> Vec<String> {
    const TEMPLATES: &[&str] = &[
        "Then she said \"{}\" and walked out of the room.",
        "I'm pretty sure the note just said \"{}\".",
        "He always answers the phone with \"{}\".",
        "Was it \"{}\", or something else?",
        "The parrot kept squawking \"{}\" all afternoon.",
        "We laughed when the baby said \"{}\".",
    ];
    let proper: Vec<&str> = phrase.split_whitespace().collect();
    let case = |w: &str| -> String {
        proper
            .iter()
            .find(|p| p.eq_ignore_ascii_case(w))
            .map_or_else(|| w.to_string(), |p| p.to_string())
    };
    near.iter()
        .take(12)
        .enumerate()
        .map(|(i, n)| {
            let words: Vec<String> = n.split(' ').map(case).collect();
            let mut quoted = words.join(" ");
            if let Some(f) = quoted.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            TEMPLATES[i % TEMPLATES.len()].replace("{}", &quoted)
        })
        .collect()
}

/// The wake phrase as Piper should say it, in a few punctuations (Piper's prosody
/// follows them).
pub fn spoken_variants(phrase: &str) -> Vec<String> {
    let words: Vec<&str> = phrase.split_whitespace().collect();
    let mut v = vec![
        format!("{phrase}."),
        format!("{phrase}!"),
        format!("{phrase}?"),
    ];
    if words.len() > 1 {
        v.push(format!("{}, {}.", words[0], words[1..].join(" ")));
    }
    v.push(phrase.to_lowercase());
    v
}

/// Everyday household sentences for generic negatives, built from templates so a
/// fresh install needs no corpus download. Sentences containing any of `exclude`'s
/// words are left out (they could contain the wake word).
pub fn everyday_sentences(exclude: &str, limit: usize) -> Vec<String> {
    const STARTS: &[&str] = &[
        "can you",
        "could you please",
        "I need to",
        "don't forget to",
        "we should",
        "let's",
        "remember to",
        "it's time to",
        "did you",
        "I want to",
        "maybe we can",
        "tomorrow we'll",
    ];
    const VERBS: &[&str] = &[
        "set a timer for",
        "turn off",
        "turn on",
        "play some",
        "call",
        "pick up",
        "clean",
        "check on",
        "make",
        "find",
        "order more",
        "put away",
        "look at",
        "start",
    ];
    const OBJECTS: &[&str] = &[
        "the kitchen lights",
        "ten minutes",
        "the music in the living room",
        "grandma",
        "the kids from school",
        "the dishes",
        "the weather for Saturday",
        "dinner",
        "the car keys",
        "milk and bread",
        "the laundry",
        "the photos from the trip",
        "the oven",
        "the dog",
        "the back door",
        "the news",
        "a cup of tea",
        "the garden",
        "the movie",
        "breakfast",
    ];
    const ENDS: &[&str] = &[
        "",
        " before we leave",
        " this afternoon",
        " right now",
        " later tonight",
        " please",
    ];
    let banned: Vec<String> = exclude.split_whitespace().map(str::to_lowercase).collect();
    let mut out = Vec::new();
    // A fixed stride through the combinations so each start, verb and object
    // appears evenly however small `limit` is.
    let total = STARTS.len() * VERBS.len() * OBJECTS.len() * ENDS.len();
    let mut k = 0usize;
    let step = 7919; // prime, coprime to `total`
    for _ in 0..total {
        k = (k + step) % total;
        let (s, rest) = (k % STARTS.len(), k / STARTS.len());
        let (v, rest) = (rest % VERBS.len(), rest / VERBS.len());
        let (o, e) = (rest % OBJECTS.len(), rest / OBJECTS.len());
        let line = format!(
            "{} {} {}{}.",
            STARTS[s],
            VERBS[v],
            OBJECTS[o],
            ENDS[e % ENDS.len()]
        );
        let lower = line.to_lowercase();
        if banned
            .iter()
            .any(|b| lower.split(|c: char| !c.is_alphanumeric()).any(|w| w == b))
        {
            continue;
        }
        let mut line = line;
        if let Some(f) = line.get_mut(0..1) {
            f.make_ascii_uppercase();
        }
        out.push(line);
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_what_was_typed() {
        assert_eq!(normalize("  okay,   BRUTUS!! "), "Okay Brutus");
        assert_eq!(slug("Okay Brutus"), "okay_brutus");
        assert_eq!(slug("!!!"), "wake_word");
    }

    #[test]
    fn counts_syllables_closely_enough() {
        for (w, n) in [
            ("okay", 2),
            ("brutus", 2),
            ("hey", 1),
            ("jarvis", 2),
            ("computer", 3),
            ("anamanti", 4),
            ("mike", 1),
            ("table", 2),
        ] {
            assert_eq!(estimate_syllables(w), n, "{w}");
        }
    }

    #[test]
    fn okay_brutus_is_fine_and_gets_okay_but() {
        let c = check_phrase("okay brutus");
        assert!(c.ok);
        assert_eq!(c.syllables, 4);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert!(
            c.near_misses.iter().any(|n| n == "okay but"),
            "{:?}",
            c.near_misses
        );
        assert!(c.near_misses.iter().any(|n| n == "hey brutus"));
        // Sound-alike leads are still the wake word.
        assert!(!c
            .near_misses
            .iter()
            .any(|n| n == "ok brutus" || n == "oh brutus"));
        assert!(
            c.read_aloud.iter().any(|l| l.contains("\"Hey Brutus\"")),
            "{:?}",
            c.read_aloud
        );
        assert!(c
            .near_misses
            .iter()
            .any(|n| n == "okay trutus" || n == "okay drutus"));
        assert!(!c.near_misses.iter().any(|n| n == "okay brutus"));
        assert!(!c.read_aloud.is_empty());
    }

    #[test]
    fn weak_phrases_get_advice() {
        let short = check_phrase("hey");
        assert!(short.ok);
        assert!(short.warnings.len() >= 2);
        assert!(!check_phrase("   ").ok);
        assert!(!check_phrase("one two three four five six").ok);
        assert!(check_phrase("hey robot 9")
            .warnings
            .iter()
            .any(|w| w.contains("numbers")));
    }

    #[test]
    fn everyday_sentences_are_varied_and_avoid_the_phrase() {
        let s = everyday_sentences("Okay Kitchen", 500);
        assert_eq!(s.len(), 500);
        assert!(s.iter().all(|l| !l.to_lowercase().contains("kitchen")));
        let unique: std::collections::HashSet<_> = s.iter().collect();
        assert_eq!(unique.len(), 500);
        assert!(s[0].chars().next().unwrap().is_uppercase());
    }

    #[test]
    fn spoken_variants_cover_punctuation() {
        let v = spoken_variants("Okay Brutus");
        assert!(v.contains(&"Okay, Brutus.".to_string()));
        assert!(v.contains(&"okay brutus".to_string()));
    }
}

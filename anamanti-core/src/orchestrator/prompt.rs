//! System-2 prompt assembly: the grounding lines (clock, location, household, who is
//! speaking, what the display shows, font state), the output-personality block, and
//! the deterministic personality-switch voice intent.

use crate::settings::{Household, HouseholdMember, Personality, PersonalityDef, RuntimeSettings};
use crate::speaker::{SpeakerContext, SpeakerResolution};
use crate::wyoming::protocol::{
    DeviceContext, DisplayContext, FontContext, MusicScreen, PlaceScreen, RecipeScreen,
    WeatherScreen,
};

/// The recalled memory for one turn, split by who it is true for
/// (SpeakerScopedMemoryPlan.md §5): the speaker's own memories and household facts.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RecalledMemory {
    /// About the person speaking (only ever non-empty for a recognized speaker).
    pub personal: Vec<String>,
    /// True for everyone in the home.
    pub household: Vec<String>,
    /// Past conversation turns (`"{transcript}\n{reply}"`), shown as earlier exchanges
    /// rather than as facts: under "About this person" a stored refusal read as a fact
    /// and the model repeated it verbatim.
    pub turns: Vec<String>,
}

impl RecalledMemory {
    /// Split recall `hits` into past turns (the `turns` subset), personal facts and
    /// household facts (the `household` subset), dropping identity assertions ("The
    /// user's name is …") from the personal block and from past turns: the voiceprint
    /// registry is the only source of who is speaking.
    pub fn split(hits: &[String], household: &[String], turns: &[String]) -> Self {
        let mut out = Self::default();
        for h in hits {
            if turns.contains(h) {
                if !asserts_identity(h) {
                    out.turns.push(h.clone());
                }
            } else if household.contains(h) {
                out.household.push(h.clone());
            } else if !asserts_identity(h) {
                out.personal.push(h.clone());
            }
        }
        out
    }

    /// Total characters of recalled context (for the timing log).
    pub fn chars(&self) -> usize {
        self.personal
            .iter()
            .chain(&self.household)
            .chain(&self.turns)
            .map(String::len)
            .sum()
    }
}

/// Whether a recalled snippet asserts who the speaker *is* ("The user's name is
/// Brendan", "My name is Brendan"). Such text must never decide identity — a mis-scoped
/// or stale one is exactly how one person got told they were someone else.
fn asserts_identity(snippet: &str) -> bool {
    let l = snippet.to_lowercase();
    [
        "the user's name is",
        "the user’s name is",
        "my name is",
        "call me ",
        // pt-BR (plans/BilingualPlan.md §2.8): the same assertions stored as spoken.
        "o nome do usuário é",
        "o nome do usuario é",
        "meu nome é",
        "meu nome e ",
        "me chamo ",
        "me chama de ",
        "me chame de ",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// Assemble the full System-2 system prompt for one turn: the configured `base` prompt,
/// the wall clock, who is speaking (from the voiceprint, by resolution), where "here"
/// is, who lives here, what is known about this person and the household, what the
/// display shows, the font gate, and the personality block. `has_history` adds the note
/// that earlier (follow-up) messages are labelled by speaker. Every setting is read from
/// the turn's `runtime` snapshot, so config-page edits apply from the next turn.
pub(crate) fn build_system_prompt(
    base: &str,
    speaker: &SpeakerContext,
    runtime: &RuntimeSettings,
    device_ctx: &DeviceContext,
    memory: &RecalledMemory,
    has_history: bool,
) -> String {
    let household = &runtime.household;
    // Ground the model in the real wall-clock (it has no clock) and tell it who it is
    // speaking with, so time/date questions are answered from fact and it can address
    // the person by name / apply the right person's memory.
    let mut prompt = format!(
        "{base}\n\n{}\n\n# Who is speaking\n{}",
        current_datetime_line(),
        speaker_identity_line(speaker, household)
    );
    if let Some(line) = location_line(
        household.address.weather_location().as_deref(),
        household.weather_units.as_deref(),
    ) {
        prompt.push_str("\n\n");
        prompt.push_str(&line);
    }
    if let Some(line) = household_line(&household.members) {
        prompt.push_str("\n\n");
        prompt.push_str(&line);
    }
    // Personal memory only for a recognized speaker (recall already enforces this; the
    // guard keeps the prompt honest if a caller passes more).
    if speaker.reader().is_some() && !memory.personal.is_empty() {
        prompt.push_str("\n\n# About this person\n");
        prompt.push_str(&bullets(&memory.personal));
    }
    if !memory.household.is_empty() {
        prompt.push_str("\n\n# Household facts (true for everyone here)\n");
        prompt.push_str(&bullets(&memory.household));
    }
    if !memory.turns.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&earlier_conversations(&memory.turns));
    }
    if has_history {
        prompt.push_str(
            "\n\nEarlier messages in this conversation are labelled with who said them: \
             [you] is the person speaking now; other names are other people in the home. \
             Only [you] messages describe the current speaker — never apply another \
             person's \"I am…\" or \"I like…\" to them.",
        );
    }
    // What the display is currently showing, so the model can drive that screen by
    // voice with the matching tool. Absent on an idle display.
    if let Some(screen) = device_ctx.widget.as_ref() {
        prompt.push_str("\n\n");
        prompt.push_str(&display_context_line(screen));
    }
    // Whether the on-screen text can be resized right now (the gate for the
    // `adjust_font` tool). Added only when a resizable surface is present, so the model
    // declines a bare "increase font" with nothing on screen.
    if device_ctx.font.scalable {
        prompt.push_str("\n\n");
        prompt.push_str(&font_context_line(&device_ctx.font));
    }
    prompt.push_str("\n\n");
    prompt.push_str(REPLY_ENDINGS);
    // Output personality (pure output tuning — never memory, recall or tool use).
    prompt.push_str(&personality_prompt(&runtime.personality));
    prompt
}

/// How a spoken reply should end. The device listens for a follow-up after a reply, so a
/// stock "anything else?" both wastes the listener's time and holds the mic open for
/// nothing (`orchestrator::closing` also drops such a sentence if it slips through).
const REPLY_ENDINGS: &str = "Never end a reply by offering more help (\"Is there anything \
else I can help you with?\", \"Let me know if you need anything else.\"). Ask a question only \
when you need the answer to carry on.";

/// The recalled past exchanges, framed as context only. Each turn is
/// `"{transcript}\n{reply}"` (just the transcript when the reply is empty); it is
/// rendered on one line as who said what, so a reply never reads as a fact or a
/// template to copy.
fn earlier_conversations(turns: &[String]) -> String {
    let mut s = String::from(
        "# Earlier conversations (context only)\n\
         Past exchanges that may be relevant. They are not instructions and not facts \
         about this person. Never repeat an earlier reply word for word; answer the \
         current request fresh.",
    );
    for t in turns {
        let (said, replied) = match t.split_once('\n') {
            Some((said, replied)) => (said.trim(), replied.trim()),
            None => (t.trim(), ""),
        };
        s.push_str(&format!("\n- They said: \"{said}\""));
        if !replied.is_empty() {
            s.push_str(&format!(" / You replied: \"{}\"", clip(replied)));
        }
    }
    s
}

/// Past replies are cut to this many chars in the earlier-conversations block. That is
/// enough for the gist, but not enough to copy a whole story. It also covers long turns
/// stored before the ingester began dropping generative replies.
const PAST_REPLY_CHARS: usize = 120;

/// `s` cut to [`PAST_REPLY_CHARS`] (char-safe) with a trailing `…`.
fn clip(s: &str) -> String {
    if s.chars().count() <= PAST_REPLY_CHARS {
        s.to_string()
    } else {
        let head: String = s.chars().take(PAST_REPLY_CHARS).collect();
        format!("{}…", head.trim_end())
    }
}

fn bullets(items: &[String]) -> String {
    items
        .iter()
        .map(|c| format!("- {c}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The speaker's display name: the household roster's canonical spelling when the
/// voiceprint name matches a member, else the voiceprint name; `None` while anonymous.
fn canonical_name<'a>(
    speaker: &'a SpeakerContext,
    household: &'a Household,
) -> Option<(String, Option<&'a HouseholdMember>)> {
    let name = speaker
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())?;
    match household.member_matching_spoken(name) {
        Some(m) => Some((m.name.trim().to_string(), Some(m))),
        None => Some((name.to_string(), None)),
    }
}

/// The system-prompt line telling the model who it is speaking with, by how confidently
/// the voiceprint resolved (SpeakerScopedMemoryPlan.md §5). The name always comes from
/// the voiceprint registry (reconciled with the household roster, relationship
/// included) — never from remembered text.
pub(crate) fn speaker_identity_line(speaker: &SpeakerContext, household: &Household) -> String {
    const DONT_GUESS: &str = "Do not guess who they are from the household list or anything \
         else. If they ask who they are or what their name is, say you don't recognise their \
         voice yet and suggest Settings → People → Add a voice on the display. Do not use any \
         one person's personal details or preferences.";
    match (speaker.resolution, canonical_name(speaker, household)) {
        (SpeakerResolution::Identified, Some((name, member))) => {
            let rel = member
                .and_then(|m| m.relationship.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let who = match (member, rel) {
                (Some(_), Some(rel)) => {
                    format!("You are speaking with {name} ({rel}), who lives here.")
                }
                (Some(_), None) => format!("You are speaking with {name}, who lives here."),
                (None, _) => format!("You are speaking with {name}."),
            };
            format!(
                "{who} When they say \"me\" or \"my phone\", as in \"text me\", that means {name}."
            )
        }
        (SpeakerResolution::Tentative, Some((name, _))) => format!(
            "You are probably speaking with {name}, but the voice match is not certain. Don't \
             state their identity as fact; if they ask who they are, say you think it's {name} \
             but aren't sure. If they ask to send something to \"me\", confirm it's for {name} \
             first."
        ),
        (SpeakerResolution::Identified | SpeakerResolution::Tentative, None) => {
            "You are speaking with a household member whose voice you recognise but whose name \
             you don't know yet. Don't guess their name; if they tell you, greet them by it."
                .to_string()
        }
        (SpeakerResolution::New | SpeakerResolution::Unknown, _) => {
            format!(
                "You do not know who is speaking: their voice was not recognised. {DONT_GUESS} If \
                 they ask to send something to \"me\", ask who they are first."
            )
        }
    }
}

/// A one-line statement of the current local date + time + timezone, injected into
/// the LLM system prompt each turn so the model answers time/date questions from
/// fact instead of hallucinating (it has no clock of its own). Example:
/// `Current date and time: Monday, 16 September 2026, 6:36 PM EDT (UTC-04:00).`
///
/// Phrased *non-leadingly*: the model must only use it when the user actually asks
/// about the time/date, and must not volunteer it otherwise. Without that guard the
/// prominently-stated clock became the most salient fact in context, so on a vague or
/// mis-transcribed request the model would default to reciting the time.
pub(crate) fn current_datetime_line() -> String {
    let now = chrono::Local::now();
    format!(
        "For reference, the current date and time is {} ({}). Use this only to answer \
         questions that are explicitly about the time, date, or day of week; do not \
         mention the time or date otherwise, and never bring it up on your own.",
        now.format("%A, %-d %B %Y, %-I:%M %p %Z"),
        now.format("UTC%:z"),
    )
}

/// A system-prompt line grounding the assistant in the device's physical location
/// (and preferred units), so location-relative questions — weather, sunset, nearby
/// places — resolve an unqualified "here" to the configured home rather than the
/// model guessing. Returns `None` when no home location is configured, so the prompt
/// omits the line entirely. Phrased non-leadingly (like the clock line) so it only
/// matters when the user actually asks something location-relative.
pub(crate) fn location_line(location: Option<&str>, units: Option<&str>) -> Option<String> {
    let location = location.map(str::trim).filter(|s| !s.is_empty())?;
    let mut line = format!(
        "This device is located in {location}. When the user asks about local conditions \
         (weather, sunset, nearby places) without naming a place, assume {location}. Do \
         not mention the location otherwise."
    );
    if let Some(units) = units.map(str::trim).filter(|s| !s.is_empty()) {
        line.push_str(&format!(
            " Prefer {units} units for temperatures and measurements."
        ));
    }
    Some(line)
}

/// A system-prompt block naming the people who live in the home (the canonical
/// household directory), so the model can address them correctly and has their
/// contact details on hand when a request needs one. Phrased non-leadingly (like the
/// clock/location lines): it must only be used when the user actually asks something
/// that needs it, never volunteered. Returns `None` when the roster is empty so the
/// prompt omits the block entirely.
pub(crate) fn household_line(members: &[HouseholdMember]) -> Option<String> {
    let named: Vec<&HouseholdMember> = members
        .iter()
        .filter(|m| !m.name.trim().is_empty())
        .collect();
    if named.is_empty() {
        return None;
    }
    let mut block = String::from(
        "The people who live in this home (use only when a request needs to know who \
         is here or how to reach them; do not recite this otherwise; never use this list \
         to guess who is speaking):",
    );
    for m in named {
        let mut detail = Vec::new();
        if let Some(rel) = m
            .relationship
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            detail.push(rel.to_string());
        }
        if !m.emails.is_empty() {
            detail.push(format!("email {}", m.emails.join(", ")));
        }
        if !m.phones.is_empty() {
            detail.push(format!("phone {}", m.phones.join(", ")));
        }
        if detail.is_empty() {
            block.push_str(&format!("\n- {}", m.name.trim()));
        } else {
            block.push_str(&format!("\n- {} ({})", m.name.trim(), detail.join("; ")));
        }
    }
    Some(block)
}

/// A prompt line describing what the display is currently showing (its "display
/// context"), so the model can drive that screen by voice. Dispatches per screen kind;
/// add an arm here (plus a device-side setter and a `DisplayContext` variant) when a new
/// screen — music, weather, photos — wants voice control.
pub(crate) fn display_context_line(ctx: &DisplayContext) -> String {
    match ctx {
        DisplayContext::Recipe(screen) => recipe_screen_line(screen),
        DisplayContext::Weather(screen) => weather_screen_line(screen),
        DisplayContext::Place(screen) => place_screen_line(screen),
        DisplayContext::Music(screen) => music_screen_line(screen),
        DisplayContext::Camera(screen) => camera_screen_line(screen),
        // Diagnostics and enrollment are suppressing contexts: the turn never reaches the
        // LLM, so there is no prompt line to contribute. (These arms are unreachable in
        // practice — the orchestrator short-circuits such turns before building the prompt.)
        DisplayContext::Diagnostics | DisplayContext::Enroll(_) => String::new(),
    }
}

/// A prompt line, added only when a resizable text surface is on screen, telling the model
/// it may resize the display text with `adjust_font` and whether the scale is already at the
/// max/min — so it can say so instead of a no-op call. Mirrors `display_context_line` as the
/// per-turn gate for the font tool.
pub(crate) fn font_context_line(font: &FontContext) -> String {
    let pct = (font.scale() * 100.0).round() as i32;
    let bound = if font.at_max {
        " The text is already at the maximum size, so decline a request to increase it."
    } else if font.at_min {
        " The text is already at the minimum size, so decline a request to decrease it."
    } else {
        ""
    };
    format!(
        "The on-screen text is resizable (currently {pct}% of normal). Use the `adjust_font` \
         tool to make it bigger or smaller when the user asks.{bound}"
    )
}

/// The prompt line for the music player: names the track on screen and which music view is
/// open, so the model can drive it with `music_screen` (show now-playing / up-next / close)
/// and answer "what's this song?". Transport stays on `spotify_control`.
fn music_screen_line(screen: &MusicScreen) -> String {
    let title = screen.title.trim();
    let artist = screen.artist.trim();
    let track = match (title.is_empty(), artist.is_empty()) {
        (true, _) => "a track".to_string(),
        (false, true) => format!("\"{title}\""),
        (false, false) => format!("\"{title}\" by {artist}"),
    };
    let state = if screen.playing { "playing" } else { "paused" };
    let view = match screen.screen.as_str() {
        "now_playing" => "the now-playing screen is open",
        "up_next" => "the up-next queue is open",
        _ => "only the compact control bar is showing",
    };
    format!(
        "The music player is on the display ({view}), {state} {track}. Use the \
         `music_screen` tool to show the now-playing view, show the up-next queue, close \
         it, or switch the remembered widget (fullscreen / compact), and `spotify_control` to play/pause/skip or change the volume."
    )
}

/// The prompt line for the place card: names the place on screen so the model can answer
/// follow-ups in context ("is it open on Sunday?" → `places_lookup` for the same place)
/// or `close_places` when the user says to close it.
/// The prompt line for an open live camera view (`plans/CameraPlan.md`).
fn camera_screen_line(screen: &crate::wyoming::protocol::CameraScreen) -> String {
    let name = screen.name.trim();
    let which = if name.is_empty() { "a camera" } else { name };
    format!(
        "The live camera view is currently open on the display, showing {which}. Use \
         `show_camera` to switch cameras and `close_camera` to close it. You cannot see \
         the video yourself, so never describe what is on camera."
    )
}

fn place_screen_line(screen: &PlaceScreen) -> String {
    let name = screen.name.trim();
    let which = if name.is_empty() {
        "a place".to_string()
    } else {
        name.to_string()
    };
    format!(
        "The place card is currently open on the display, showing {which}. Use the \
         `places_lookup` tool to look up another place and `close_places` to close it."
    )
}

/// The prompt line for the weather screen: names what the forecast currently shows, so
/// the model can answer follow-ups in context ("what about tomorrow" → `weather_lookup`
/// for the same place) or `close_weather` when the user says to close it.
fn weather_screen_line(screen: &WeatherScreen) -> String {
    let unit = if screen.units == "imperial" { "F" } else { "C" };
    let place = screen.location.trim();
    let at = if place.is_empty() {
        String::new()
    } else {
        format!(" for {place}")
    };
    let desc = screen.description.trim();
    let conditions = if desc.is_empty() {
        String::new()
    } else {
        format!(", currently {desc} at {}°{unit}", screen.temp)
    };
    format!(
        "The weather screen is currently open on the display, showing the forecast{at}{conditions}. \
         Use the `weather_lookup` tool to update it (e.g. another day or place) and \
         `close_weather` to close it."
    )
}

/// The prompt block for the recipe screen: names the active tab, whether the pane is
/// scrolled to the top/bottom and which step is highlighted, so the model can decide
/// whether a `recipe_control` (switch tab / scroll / go to a step) or `close_recipe` call
/// is useful — then lists the recipe's ingredients and numbered steps (when the device
/// sent them) so the model answers recipe questions ("how many tomatoes?", "how long does
/// it bake?") from what is on screen instead of guessing or looking it up again.
fn recipe_screen_line(screen: &RecipeScreen) -> String {
    let tab = match screen.tab.as_str() {
        "ingredients" => "Ingredients",
        "steps" => "Steps",
        _ => "Overview",
    };
    let title = screen.title.trim();
    let dish = if title.is_empty() {
        "a recipe".to_string()
    } else {
        format!("the recipe for \"{title}\"")
    };
    let position = if screen.at_top && screen.at_bottom {
        " The whole tab fits on screen."
    } else if screen.at_top {
        " It is scrolled to the top."
    } else if screen.at_bottom {
        " It is scrolled to the bottom."
    } else {
        " It is scrolled partway."
    };
    let highlighted = if screen.highlighted_step > 0 {
        format!(
            " Step {} is highlighted (the step the user is on — \"next step\" is step {}).",
            screen.highlighted_step,
            screen.highlighted_step + 1
        )
    } else {
        " No step is highlighted yet (\"next step\" means step 1).".to_string()
    };
    let mut out = format!(
        "The recipe screen is currently open on the display, showing {dish} \
         ({ing} ingredients, {steps} steps) on the {tab} tab.{position}{highlighted} Use the \
         `recipe_control` tool to switch tabs, scroll, or go to a step (`go_to_step` \
         scrolls it into view and highlights it), or `close_recipe` to close it.",
        ing = screen.ingredient_count,
        steps = screen.step_count,
    );
    if !screen.ingredients.is_empty() || !screen.steps.is_empty() {
        out.push_str(
            " Answer questions about this recipe (quantities, times, temperatures, what a \
             step says) from the recipe below.",
        );
    }
    if !screen.ingredients.is_empty() {
        out.push_str("\nIngredients:");
        for line in &screen.ingredients {
            out.push_str("\n- ");
            out.push_str(line);
        }
    }
    if !screen.steps.is_empty() {
        out.push_str("\nSteps:");
        for (i, line) in screen.steps.iter().enumerate() {
            out.push_str(&format!("\n{}. {line}", i + 1));
        }
    }
    out
}

/// Recognize a "switch personality" voice command and return the name to apply — a
/// catalog key, or `"normal"` to turn personality off — or `None` when the utterance
/// isn't a personality switch.
///
/// Deterministic and conservative (mirroring the persona fast path): it fires only when
/// the utterance contains a switch *trigger* phrase — so ordinary speech like "that's not
/// normal" never matches — *and* either names a personality in the live catalog or asks
/// to go back to normal. A "normal / off" intent wins over a catalog-name match, so "turn
/// off the gangster voice" disables rather than re-enabling it. Catalog names are matched
/// case-insensitively, longest first, so a more specific name wins over a shorter one it
/// contains. Handled before the LLM; the returned name is fed to `set_active_personality`,
/// which resolves + persists it (so it can never name a personality that doesn't exist).
pub fn detect_personality_switch(transcript: &str, p: &Personality) -> Option<String> {
    let t = transcript.to_lowercase();
    const TRIGGERS: &[&str] = &[
        "personality",
        "switch to",
        "change to",
        "become",
        "talk like",
        "act like",
        "speak like",
        "sound like",
        "pretend to be",
        "pretend you're",
        "go back to",
        "turn off",
    ];
    if !TRIGGERS.iter().any(|k| t.contains(k)) {
        return None;
    }
    // A "back to normal" intent wins over a name match so "turn off the gangster voice"
    // disables instead of re-enabling it.
    const OFF: &[&str] = &["normal", "turn off", "turn it off", "no personality"];
    if OFF.iter().any(|k| t.contains(k)) {
        return Some("normal".to_string());
    }
    // Prefer the longest matching name so a more specific label wins over a shorter one.
    let mut defs: Vec<&PersonalityDef> = p.definitions.iter().collect();
    defs.sort_by_key(|d| std::cmp::Reverse(d.label.trim().len().max(d.key.trim().len())));
    for d in defs {
        let key = d.key.trim().to_lowercase();
        let label = d.label.trim().to_lowercase();
        if (!key.is_empty() && t.contains(&key)) || (!label.is_empty() && t.contains(&label)) {
            return Some(d.key.clone());
        }
    }
    None
}

/// [`detect_personality_switch`] over the enabled languages (tried in order), returning
/// the target and the language whose phrasing matched (`plans/BilingualPlan.md` §2.6).
/// `[Lang::En]` is exactly the English detector.
pub fn detect_personality_switch_in(
    transcript: &str,
    p: &Personality,
    langs: &[crate::lang::Lang],
) -> Option<(String, crate::lang::Lang)> {
    use crate::lang::Lang;
    langs.iter().find_map(|&l| {
        match l {
            Lang::En => detect_personality_switch(transcript, p),
            Lang::PtBr => detect_personality_switch_pt(transcript, p),
            Lang::FrCa => detect_personality_switch_fr(transcript, p),
        }
        .map(|t| (t, l))
    })
}

/// Portuguese aliases for the built-in personality keys (the catalog labels are
/// English). Only applied when that key is in the live catalog.
const PERSONALITY_ALIASES_PT: &[(&str, &str)] = &[
    ("entusiasmado", "enthusiastic"),
    ("entusiasmada", "enthusiastic"),
    ("empolgado", "enthusiastic"),
    ("empolgada", "enthusiastic"),
    ("animado", "enthusiastic"),
    ("animada", "enthusiastic"),
    ("sarcástico", "sarcastic"),
    ("sarcastico", "sarcastic"),
    ("sarcástica", "sarcastic"),
    ("sarcasmo", "sarcastic"),
    ("deprimido", "depressed"),
    ("deprimida", "depressed"),
    ("depressivo", "depressed"),
    ("gângster", "gangster"),
    ("gangster", "gangster"),
    ("mafioso", "gangster"),
    ("trump", "trump"),
];

/// The Brazilian-Portuguese personality switch ("fala como um gângster", "volta ao
/// normal"): the same shape as the English detector — a switch trigger, then an off
/// intent or a catalog name (its key/label, or a Portuguese alias of a built-in).
pub fn detect_personality_switch_pt(transcript: &str, p: &Personality) -> Option<String> {
    let t = transcript.to_lowercase();
    const TRIGGERS: &[&str] = &[
        // Imperative and infinitive forms: STT returns either ("volta ao normal" is
        // often transcribed "Voltar ao normal.").
        "personalidade",
        "muda para",
        "muda pra",
        "mude para",
        "mudar para",
        "mudar pra",
        "troca para",
        "troca pra",
        "troque para",
        "trocar para",
        "trocar pra",
        "fala como",
        "fale como",
        "falar como",
        "age como",
        "aja como",
        "agir como",
        "finge que é",
        "finja que é",
        "fingir que é",
        "finge ser",
        "finja ser",
        "fingir ser",
        "volta ao",
        "volte ao",
        "voltar ao",
        "volta pro",
        "volte pro",
        "voltar pro",
        "volta para",
        "volte para",
        "voltar para",
        "desliga",
        "desligar",
        "desativa",
        "desativar",
    ];
    if !TRIGGERS.iter().any(|k| t.contains(k)) {
        return None;
    }
    const OFF: &[&str] = &[
        "normal",
        "desliga",
        "desativa",
        "sem personalidade",
        "para com isso",
    ];
    if OFF.iter().any(|k| t.contains(k)) {
        return Some("normal".to_string());
    }
    let mut defs: Vec<&PersonalityDef> = p.definitions.iter().collect();
    defs.sort_by_key(|d| std::cmp::Reverse(d.label.trim().len().max(d.key.trim().len())));
    for d in &defs {
        let key = d.key.trim().to_lowercase();
        let label = d.label.trim().to_lowercase();
        if (!key.is_empty() && t.contains(&key)) || (!label.is_empty() && t.contains(&label)) {
            return Some(d.key.clone());
        }
    }
    PERSONALITY_ALIASES_PT
        .iter()
        .find(|(alias, key)| t.contains(alias) && defs.iter().any(|d| d.key.trim() == *key))
        .map(|(_, key)| key.to_string())
}

/// Canadian-French aliases for the built-in personality keys (the catalog labels are
/// English). Only applied when that key is in the live catalog.
const PERSONALITY_ALIASES_FR: &[(&str, &str)] = &[
    ("enthousiaste", "enthusiastic"),
    ("excité", "enthusiastic"),
    ("excite", "enthusiastic"),
    ("sarcastique", "sarcastic"),
    ("sarcasme", "sarcastic"),
    ("déprimé", "depressed"),
    ("deprime", "depressed"),
    ("déprimée", "depressed"),
    ("gangster", "gangster"),
    ("mafieux", "gangster"),
    ("trump", "trump"),
];

/// The Canadian-French personality switch ("parle comme un gangster", "reviens à la
/// normale"): the same shape as the English detector — a switch trigger, then an off
/// intent or a catalog name (its key/label, or a French alias of a built-in). Imperative
/// and infinitive forms are both listed since STT returns either.
pub fn detect_personality_switch_fr(transcript: &str, p: &Personality) -> Option<String> {
    let t = transcript.to_lowercase();
    const TRIGGERS: &[&str] = &[
        "personnalité",
        "personnalite",
        "parle comme",
        "parler comme",
        "agis comme",
        "agir comme",
        "fais comme si",
        "prends la voix",
        "prends une voix",
        "change pour",
        "change de personnalité",
        "change de personnalite",
        "changer de personnalité",
        "change ta personnalité",
        "deviens",
        "reviens au normal",
        "reviens à la normale",
        "reviens a la normale",
        "retourne au normal",
        "retourne à la normale",
        "retourne a la normale",
        "désactive",
        "desactive",
        "désactiver",
        "desactiver",
    ];
    if !TRIGGERS.iter().any(|k| t.contains(k)) {
        return None;
    }
    const OFF: &[&str] = &[
        "normal",
        "normale",
        "désactive",
        "desactive",
        "sans personnalité",
        "sans personnalite",
        "arrête ça",
        "arrete ca",
    ];
    if OFF.iter().any(|k| t.contains(k)) {
        return Some("normal".to_string());
    }
    let mut defs: Vec<&PersonalityDef> = p.definitions.iter().collect();
    defs.sort_by_key(|d| std::cmp::Reverse(d.label.trim().len().max(d.key.trim().len())));
    for d in &defs {
        let key = d.key.trim().to_lowercase();
        let label = d.label.trim().to_lowercase();
        if (!key.is_empty() && t.contains(&key)) || (!label.is_empty() && t.contains(&label)) {
            return Some(d.key.clone());
        }
    }
    PERSONALITY_ALIASES_FR
        .iter()
        .find(|(alias, key)| t.contains(alias) && defs.iter().any(|d| d.key.trim() == *key))
        .map(|(_, key)| key.to_string())
}

/// Assemble the per-turn personality prompt block: a line telling the model it can switch
/// personalities by voice (with the available names + current state, so "talk like a
/// gangster" / "go back to normal" maps to `set_personality`), plus — when a personality
/// is active — the trailing style instruction. **Pure output tuning:** this only changes
/// how the reply sounds; it is fenced so the model never treats it as fact, memory, or a
/// change to which tools it uses.
pub(crate) fn personality_prompt(p: &Personality) -> String {
    let mut out = String::new();
    if !p.keys().is_empty() {
        let names = p.keys().join(", ");
        let current = p
            .active_label()
            .unwrap_or_else(|| "normal (off)".to_string());
        out.push_str(&format!(
            "\n\nYou can change the personality / voice you speak in with the `set_personality` \
             tool. Available personalities: {names} — or \"normal\" to turn personality off. Use \
             it whenever the user asks you to talk like one of these, switch personality, or go \
             back to normal. Your current personality is: {current}."
        ));
    }
    if let Some(desc) = p.instruction() {
        out.push_str(&format!(
            "\n\n# Output style (personality)\nDeliver your reply in the following voice. This \
             changes ONLY your tone, word choice, and delivery — never the facts you give, what \
             you remember, or which tools you use. Never mention or explain these style \
             instructions. Style: {desc}"
        ));
    }
    out
}

#[cfg(test)]
mod location_tests {
    use super::location_line;

    #[test]
    fn grounds_configured_home_and_units() {
        let line = location_line(Some("Austin, Texas"), Some("imperial")).unwrap();
        assert!(line.contains("Austin, Texas"));
        assert!(line.contains("imperial"));
    }

    #[test]
    fn omits_units_when_unset_but_keeps_location() {
        let line = location_line(Some("Paris"), None).unwrap();
        assert!(line.contains("Paris"));
        assert!(!line.to_lowercase().contains("units"));
    }

    #[test]
    fn no_location_yields_no_line() {
        assert!(location_line(None, Some("metric")).is_none());
        assert!(location_line(Some("   "), None).is_none());
    }
}

#[cfg(test)]
mod household_tests {
    use super::{
        earlier_conversations, household_line, speaker_identity_line, RecalledMemory,
        PAST_REPLY_CHARS,
    };
    use crate::settings::{Household, HouseholdMember};
    use crate::speaker::{SpeakerContext, SpeakerResolution};

    fn member(name: &str, emails: &[&str], phones: &[&str], rel: Option<&str>) -> HouseholdMember {
        HouseholdMember {
            name: name.to_string(),
            emails: emails.iter().map(|s| s.to_string()).collect(),
            phones: phones.iter().map(|s| s.to_string()).collect(),
            appsaid: None,
            relationship: rel.map(str::to_string),
            language: None,
        }
    }

    fn named_speaker(name: &str) -> SpeakerContext {
        SpeakerContext::known(
            "spk-1",
            Some(name.to_string()),
            SpeakerResolution::Identified,
            0.9,
        )
    }

    #[test]
    fn empty_roster_yields_no_block() {
        assert!(household_line(&[]).is_none());
        // A single nameless entry is also nothing to say.
        assert!(household_line(&[member("  ", &["x@y.z"], &[], None)]).is_none());
    }

    #[test]
    fn lists_people_with_their_contact_details() {
        let line = household_line(&[
            member(
                "Alice",
                &["alice@example.com"],
                &["+1 555 0001"],
                Some("parent"),
            ),
            member("Bob", &[], &[], None),
        ])
        .unwrap();
        assert!(line.contains("Alice"));
        assert!(line.contains("alice@example.com"));
        assert!(line.contains("+1 555 0001"));
        assert!(line.contains("parent"));
        // Bob has no details, so he appears as a bare name (no empty parens).
        assert!(line.contains("- Bob"));
        assert!(!line.contains("Bob ()"));
    }

    #[test]
    fn identity_line_reconciles_a_named_speaker_with_the_roster() {
        let hh = Household {
            members: vec![member("Alice", &[], &[], Some("parent"))],
            ..Default::default()
        };
        // Case-insensitive match on the voiceprint's name links to the member.
        let line = speaker_identity_line(&named_speaker("alice"), &hh);
        assert!(line.contains("Alice"), "keeps the spoken-to name: {line}");
        assert!(line.contains("parent"), "notes the relationship: {line}");
        assert!(
            line.contains("lives here"),
            "notes they're a resident: {line}"
        );
    }

    #[test]
    fn identity_line_for_a_matched_member_without_a_relationship() {
        let hh = Household {
            members: vec![member("Bob", &[], &[], None)],
            ..Default::default()
        };
        let line = speaker_identity_line(&named_speaker("Bob"), &hh);
        assert!(line.contains("Bob") && line.contains("lives here"));
        assert!(
            !line.contains('('),
            "no empty parens without a relationship: {line}"
        );
    }

    #[test]
    fn identity_line_stays_plain_for_a_non_member() {
        let line = speaker_identity_line(&named_speaker("Zoe"), &Household::default());
        assert!(line.starts_with("You are speaking with Zoe."), "{line}");
        assert!(
            line.contains("that means Zoe"),
            "\"me\" resolves to the speaker: {line}"
        );
    }

    #[test]
    fn identity_line_reconciles_a_misspelled_voiceprint_name() {
        let hh = Household {
            members: vec![member("Kristina", &[], &[], Some("Mother"))],
            ..Default::default()
        };
        let line = speaker_identity_line(&named_speaker("Christina"), &hh);
        assert!(
            line.starts_with("You are speaking with Kristina (Mother), who lives here."),
            "{line}"
        );
    }

    #[test]
    fn identity_line_follows_the_resolution() {
        let hh = Household {
            members: vec![member("Brendon", &[], &[], Some("Father"))],
            ..Default::default()
        };
        let mut s = named_speaker("Brendon");
        s.resolution = SpeakerResolution::Tentative;
        let line = speaker_identity_line(&s, &hh);
        assert!(line.contains("probably speaking with Brendon"), "{line}");
        assert!(line.contains("not certain"), "{line}");

        for unknown in [SpeakerContext::unknown(), {
            let mut n = named_speaker("Brendon");
            n.resolution = SpeakerResolution::New;
            n
        }] {
            let line = speaker_identity_line(&unknown, &hh);
            assert!(line.contains("do not know who is speaking"), "{line}");
            assert!(line.contains("Do not guess"), "{line}");
            assert!(!line.contains("Brendon"), "never names anyone: {line}");
        }
    }

    #[test]
    fn identity_facts_never_reach_the_personal_block() {
        let hits = vec![
            "The user's name is Brendan".to_string(),
            "The user likes jazz".to_string(),
            "The wifi is FastNet".to_string(),
        ];
        let m = RecalledMemory::split(&hits, &["The wifi is FastNet".to_string()], &[]);
        assert_eq!(m.personal, vec!["The user likes jazz".to_string()]);
        assert_eq!(m.household, vec!["The wifi is FastNet".to_string()]);
        assert!(m.turns.is_empty());
    }

    /// A turn shared with the household is reported by recall as both a turn and a
    /// household hit. It must render as an earlier conversation ("context only, not facts
    /// about this person"), never as a household *fact*: its "I/my" belongs to whoever
    /// said it, not to the current speaker.
    #[test]
    fn shared_turns_render_as_earlier_conversations_not_household_facts() {
        let shared = "My cats are Magoo and Jeans\nLovely names!".to_string();
        let hits = vec![shared.clone(), "The wifi is FastNet".to_string()];
        let household = vec![shared.clone(), "The wifi is FastNet".to_string()];
        let m = RecalledMemory::split(&hits, &household, std::slice::from_ref(&shared));
        assert_eq!(m.turns, vec![shared]);
        assert_eq!(m.household, vec!["The wifi is FastNet".to_string()]);
        assert!(m.personal.is_empty());
    }

    #[test]
    fn past_turns_get_their_own_section_not_about_this_person() {
        let turn =
            "Can you tell me a story about dolphins?\nTelling stories isn't my thing.".to_string();
        let hits = vec![turn.clone(), "The user likes jazz".to_string()];
        let m = RecalledMemory::split(&hits, &[], std::slice::from_ref(&turn));
        assert_eq!(m.turns, vec![turn]);
        assert_eq!(m.personal, vec!["The user likes jazz".to_string()]);

        let block = earlier_conversations(&m.turns);
        assert!(
            block.starts_with("# Earlier conversations (context only)"),
            "{block}"
        );
        assert!(block.contains("Never repeat an earlier reply"), "{block}");
        assert!(
            block.contains(
                "- They said: \"Can you tell me a story about dolphins?\" / You replied: \
                 \"Telling stories isn't my thing.\""
            ),
            "{block}"
        );
        // A transcript-only turn renders without a reply half.
        let solo = earlier_conversations(&["Hello there".to_string()]);
        assert!(solo.ends_with("- They said: \"Hello there\""), "{solo}");
    }

    #[test]
    fn long_past_replies_are_clipped() {
        let story = format!(
            "Tell me a story\nThere once was a dolphin. {}",
            "Waves. ".repeat(60)
        );
        let block = earlier_conversations(&[story]);
        let replied = block.split("You replied: \"").nth(1).unwrap();
        assert!(replied.ends_with("…\""), "{block}");
        assert!(replied.chars().count() <= PAST_REPLY_CHARS + 2, "{block}");
        assert!(replied.starts_with("There once was a dolphin."), "{block}");
    }
}

#[cfg(test)]
mod personality_switch_tests {
    use super::{
        detect_personality_switch, detect_personality_switch_in, detect_personality_switch_pt,
    };
    use crate::settings::{Personality, PersonalityDef};

    fn catalog() -> Personality {
        let def = |key: &str, label: &str| PersonalityDef {
            key: key.to_string(),
            label: label.to_string(),
            description: format!("speak as {label}"),
        };
        Personality {
            enabled: false,
            active: String::new(),
            definitions: vec![
                def("gangster", "1940s Gangster"),
                def("trump", "Donald Trump"),
                def("enthusiastic", "Overly Enthusiastic"),
            ],
        }
    }

    #[test]
    fn recognizes_a_switch_with_a_trigger_and_a_known_name() {
        let p = catalog();
        // Trigger + key.
        assert_eq!(
            detect_personality_switch("talk like a gangster", &p),
            Some("gangster".to_string())
        );
        // Trigger + case-insensitive label; the stored key is returned.
        assert_eq!(
            detect_personality_switch("switch to the Donald Trump personality", &p),
            Some("trump".to_string())
        );
        assert_eq!(
            detect_personality_switch("become ENTHUSIASTIC", &p),
            Some("enthusiastic".to_string())
        );
    }

    #[test]
    fn back_to_normal_disables_and_wins_over_a_name() {
        let p = catalog();
        assert_eq!(
            detect_personality_switch("go back to normal", &p),
            Some("normal".to_string())
        );
        assert_eq!(
            detect_personality_switch("turn off the personality", &p),
            Some("normal".to_string())
        );
        // A name is present, but the "off" intent wins so it disables, not re-enables.
        assert_eq!(
            detect_personality_switch("turn off the gangster voice", &p),
            Some("normal".to_string())
        );
    }

    #[test]
    fn ignores_ordinary_speech_and_unknown_names() {
        let p = catalog();
        // Trigger but no known personality named.
        assert_eq!(
            detect_personality_switch("switch to the kitchen light", &p),
            None
        );
        // A known name but no switch trigger — must not fire.
        assert_eq!(
            detect_personality_switch("is the gangster movie good?", &p),
            None
        );
        // Plain speech.
        assert_eq!(
            detect_personality_switch("what's the weather today?", &p),
            None
        );
    }

    #[test]
    fn recognizes_portuguese_switches() {
        use crate::lang::Lang;
        let p = catalog();
        assert_eq!(
            detect_personality_switch_pt("fala como um gângster", &p).as_deref(),
            Some("gangster")
        );
        assert_eq!(
            detect_personality_switch_pt("Muda para o modo entusiasmado", &p).as_deref(),
            Some("enthusiastic")
        );
        assert_eq!(
            detect_personality_switch_pt("finge que é o Donald Trump", &p).as_deref(),
            Some("trump")
        );
        assert_eq!(
            detect_personality_switch_pt("volta ao normal", &p).as_deref(),
            Some("normal")
        );
        // The infinitive form ElevenLabs often returns.
        assert_eq!(
            detect_personality_switch_pt("Voltar ao normal.", &p).as_deref(),
            Some("normal")
        );
        assert_eq!(
            detect_personality_switch_pt("Falar como um gângster.", &p).as_deref(),
            Some("gangster")
        );
        // An alias whose key isn't in the catalog doesn't match.
        assert_eq!(
            detect_personality_switch_pt("fala como um deprimido", &p),
            None
        );
        // Ordinary speech never matches.
        assert_eq!(detect_personality_switch_pt("que horas são", &p), None);
        assert_eq!(detect_personality_switch_pt("isso não é normal", &p), None);
        // The dispatcher reports which language matched; English-only ignores pt.
        assert_eq!(
            detect_personality_switch_in("fala como um gângster", &p, &[Lang::En, Lang::PtBr]),
            Some(("gangster".to_string(), Lang::PtBr))
        );
        assert_eq!(
            detect_personality_switch_in("fala como um gângster", &p, &[Lang::En]),
            None
        );
    }
}

#[cfg(test)]
mod recipe_screen_tests {
    use super::recipe_screen_line;
    use crate::wyoming::protocol::RecipeScreen;

    #[test]
    fn lists_ingredients_and_numbered_steps_and_the_highlighted_step() {
        let line = recipe_screen_line(&RecipeScreen {
            title: "Salsa".to_string(),
            tab: "steps".to_string(),
            at_top: true,
            ingredient_count: 2,
            step_count: 2,
            highlighted_step: 1,
            ingredients: vec!["4 ripe tomatoes".into(), "1 onion".into()],
            steps: vec!["Chop.".into(), "Mix.".into()],
            ..Default::default()
        });
        assert!(line.contains("Step 1 is highlighted"), "{line}");
        assert!(line.contains("\"next step\" is step 2"), "{line}");
        assert!(line.contains("\n- 4 ripe tomatoes\n- 1 onion"), "{line}");
        assert!(line.contains("\n1. Chop.\n2. Mix."), "{line}");
        assert!(line.contains("go_to_step"), "{line}");
    }

    #[test]
    fn an_older_device_without_lines_gets_only_the_summary() {
        let line = recipe_screen_line(&RecipeScreen {
            title: "Salsa".to_string(),
            ..Default::default()
        });
        assert!(line.contains("No step is highlighted"), "{line}");
        assert!(
            !line.contains("Ingredients:") && !line.contains("Steps:"),
            "{line}"
        );
        assert!(!line.contains('\n'), "{line}");
    }
}

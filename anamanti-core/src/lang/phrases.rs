//! Localized spoken replies for every deterministic (non-LLM) path.
//!
//! The rule (`plans/BilingualPlan.md` §2.2): no spoken English literal lives outside
//! this module (and the Home Assistant replies in `home_assistant::pt`). Each function
//! takes the turn's [`Lang`]; the [`Lang::En`] arm is **byte-for-byte the pre-bilingual
//! string**, so English output never changes (the tests here pin that).
//!
//! Portuguese text is written for Piper's `pt_BR` voices (espeak-ng phonemizer): the
//! feminine numbers that espeak would read as masculine (`1 hora` → "um hora") are
//! spelled out ("uma hora", "duas horas"), and units are words, not symbols.

use chrono::{DateTime, Datelike, TimeZone, Timelike};

use super::Lang;
use crate::speaker::SpeakerResolution;

// ---------------------------------------------------------------- generic acks

/// A bare acknowledgement (dismissing a screen, ending the conversation).
pub fn okay(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Okay.",
        Lang::PtBr => "Tudo bem.",
        Lang::FrCa => "D'accord.",
    }
}

// ---------------------------------------------------------------- durations

/// The timer phrasing of a duration (the [`crate::speech::DurationStyle::Exact`] style):
/// "10 minutes" / "10 minutos", "1 hour 30 minutes" / "uma hora e 30 minutos".
pub fn duration(lang: Lang, secs: u64) -> String {
    match lang {
        Lang::En => crate::speech::duration(secs as f64, crate::speech::DurationStyle::Exact),
        Lang::PtBr => pt_duration(secs).0,
        Lang::FrCa => fr_duration(secs),
    }
}

/// Portuguese "h horas, m minutos e s segundos", plus whether the phrase is grammatically
/// singular (exactly one of one unit — "um minuto"), for verb agreement ("Falta" vs
/// "Faltam").
fn pt_duration(secs: u64) -> (String, bool) {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let mut parts: Vec<String> = Vec::new();
    if h > 0 {
        parts.push(match h {
            1 => "uma hora".to_string(),
            2 => "duas horas".to_string(),
            n => format!("{n} horas"),
        });
    }
    if m > 0 {
        parts.push(match m {
            1 => "um minuto".to_string(),
            n => format!("{n} minutos"),
        });
    }
    if s > 0 {
        parts.push(match s {
            1 => "um segundo".to_string(),
            n => format!("{n} segundos"),
        });
    }
    let singular = parts.len() == 1 && (h == 1 || m == 1 || s == 1) && (h + m + s == 1);
    let text = match parts.len() {
        0 => "0 segundos".to_string(),
        1 => parts.remove(0),
        _ => {
            let last = parts.pop().unwrap();
            format!("{} e {last}", parts.join(", "))
        }
    };
    (text, singular)
}

/// Canadian French "h heures, m minutes et s secondes". Only `1` is spelled ("une") so
/// espeak's `fr` phonemizer reads the feminine noun (`1 heure` → "un heure"); other
/// numbers are digits, which it reads correctly. Hour/minute/second nouns don't change
/// with plurality the way Portuguese verbs do, so there's no singular flag.
fn fr_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let mut parts: Vec<String> = Vec::new();
    if h > 0 {
        parts.push(match h {
            1 => "une heure".to_string(),
            n => format!("{n} heures"),
        });
    }
    if m > 0 {
        parts.push(match m {
            1 => "une minute".to_string(),
            n => format!("{n} minutes"),
        });
    }
    if s > 0 {
        parts.push(match s {
            1 => "une seconde".to_string(),
            n => format!("{n} secondes"),
        });
    }
    match parts.len() {
        0 => "0 seconde".to_string(),
        1 => parts.remove(0),
        _ => {
            let last = parts.pop().unwrap();
            format!("{} et {last}", parts.join(", "))
        }
    }
}

// ---------------------------------------------------------------- timers (System-1)

/// "Timer set for 10 minutes."
pub fn timer_set(lang: Lang, secs: u64) -> String {
    match lang {
        Lang::En => format!("Timer set for {}.", duration(lang, secs)),
        Lang::PtBr => format!("Timer de {} iniciado.", duration(lang, secs)),
        Lang::FrCa => format!("Minuterie réglée pour {}.", duration(lang, secs)),
    }
}

/// "Okay, I've cancelled your timer(s)."
pub fn timers_cancelled(lang: Lang, several: bool) -> &'static str {
    match (lang, several) {
        (Lang::En, true) => "Okay, I've cancelled your timers.",
        (Lang::En, false) => "Okay, I've cancelled your timer.",
        (Lang::PtBr, true) => "Tudo bem, cancelei os timers.",
        (Lang::PtBr, false) => "Tudo bem, cancelei o timer.",
        (Lang::FrCa, true) => "D'accord, j'ai annulé vos minuteries.",
        (Lang::FrCa, false) => "D'accord, j'ai annulé votre minuterie.",
    }
}

/// "You have 5 minutes left." — or "just about up" when nothing meaningful remains.
pub fn timer_remaining(lang: Lang, secs: Option<u64>) -> String {
    match (lang, secs) {
        (Lang::En, Some(s)) if s > 0 => format!("You have {} left.", duration(lang, s)),
        (Lang::En, _) => "Your timer is just about up.".to_string(),
        (Lang::PtBr, Some(s)) if s > 0 => {
            let (d, singular) = pt_duration(s);
            if singular {
                format!("Falta {d}.")
            } else {
                format!("Faltam {d}.")
            }
        }
        (Lang::PtBr, _) => "O timer está quase acabando.".to_string(),
        (Lang::FrCa, Some(s)) if s > 0 => format!("Il reste {}.", fr_duration(s)),
        (Lang::FrCa, _) => "Votre minuterie est presque terminée.".to_string(),
    }
}

/// "You don't have any timers running."
pub fn no_timers(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "You don't have any timers running.",
        Lang::PtBr => "Você não tem nenhum timer ativo.",
        Lang::FrCa => "Vous n'avez aucune minuterie en cours.",
    }
}

/// "Added 5 minutes to your timer." / "Took 1 minute off your timer."
pub fn timer_adjusted(lang: Lang, added: bool, secs: u64) -> String {
    let d = duration(lang, secs);
    match (lang, added) {
        (Lang::En, true) => format!("Added {d} to your timer."),
        (Lang::En, false) => format!("Took {d} off your timer."),
        (Lang::PtBr, true) => format!("Adicionei {d} ao timer."),
        (Lang::PtBr, false) => format!("Tirei {d} do timer."),
        (Lang::FrCa, true) => format!("J'ai ajouté {d} à votre minuterie."),
        (Lang::FrCa, false) => format!("J'ai retiré {d} de votre minuterie."),
    }
}

// ---------------------------------------------------------------- alarms (fast path)

/// "Snoozing for 10 minutes." — a voice snooze of a ringing alarm.
pub fn alarm_snoozed(lang: Lang, minutes: u32) -> String {
    let d = duration(lang, u64::from(minutes) * 60);
    match lang {
        Lang::En => format!("Snoozing for {d}."),
        Lang::PtBr => format!("Soneca de {d}."),
        Lang::FrCa => format!("Rappel dans {d}."),
    }
}

/// "Alarm off." — a voice stop of a ringing alarm.
pub fn alarm_stopped(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Alarm off.",
        Lang::PtBr => "Alarme desligado.",
        Lang::FrCa => "Alarme arrêtée.",
    }
}

// ---------------------------------------------------------------- do not disturb

/// "Office is in do-not-disturb." — the refusal a spoken push gets when the display it
/// is for is in do-not-disturb (issue #213, [`crate::dnd::DndService::speech_gate`]).
/// `display` is the display's own name (not translated); empty reads "That display".
pub fn dnd_busy(lang: Lang, display: &str) -> String {
    let name = display.trim();
    match (lang, name.is_empty()) {
        (Lang::En, false) => format!("{name} is in do-not-disturb."),
        (Lang::En, true) => "That display is in do-not-disturb.".to_string(),
        (Lang::PtBr, false) => format!("{name} está no modo não perturbe."),
        (Lang::PtBr, true) => "Essa tela está no modo não perturbe.".to_string(),
        (Lang::FrCa, false) => format!("{name} est en mode ne pas déranger."),
        (Lang::FrCa, true) => "Cet écran est en mode ne pas déranger.".to_string(),
    }
}

// ---------------------------------------------------------------- morning briefing

/// A clock time as spoken inside a sentence: "6:45 AM" / "6 horas e 45" / "6 heures 45".
pub fn clock_time(lang: Lang, hour: u8, minute: u8) -> String {
    match lang {
        Lang::En => crate::timer::alarm::spoken_time(hour, minute),
        Lang::PtBr => {
            let hours = match hour {
                0 => "meia-noite".to_string(),
                1 => "uma hora".to_string(),
                2 => "duas horas".to_string(),
                12 => "meio-dia".to_string(),
                21 => "vinte e uma horas".to_string(),
                22 => "vinte e duas horas".to_string(),
                n => format!("{n} horas"),
            };
            match minute {
                0 => hours,
                m => format!("{hours} e {m}"),
            }
        }
        Lang::FrCa => {
            let hours = match hour {
                0 => "minuit".to_string(),
                12 => "midi".to_string(),
                1 => "une heure".to_string(),
                n => format!("{n} heures"),
            };
            match minute {
                0 => hours,
                m => format!("{hours} {m}"),
            }
        }
    }
}

/// "at 6:45 AM" / "às 6 horas e 45" (à uma hora, ao meio-dia) / "à 6 heures 45".
pub fn at_clock_time(lang: Lang, hour: u8, minute: u8) -> String {
    let t = clock_time(lang, hour, minute);
    match lang {
        Lang::En => format!("at {t}"),
        Lang::PtBr => match hour {
            12 => format!("ao {t}"),
            0 | 1 => format!("à {t}"),
            _ => format!("às {t}"),
        },
        Lang::FrCa => format!("à {t}"),
    }
}

/// When an alarm next rings, from `days_ahead` (0 = today) and its local date/time:
/// "tomorrow at 7 AM", "on Friday at 7 AM", "on December 24 at 7 AM" (and pt/fr).
pub fn alarm_when(
    lang: Lang,
    days_ahead: i64,
    date: chrono::NaiveDate,
    hour: u8,
    minute: u8,
) -> String {
    let at = at_clock_time(lang, hour, minute);
    let wd = date.weekday().num_days_from_monday() as usize;
    let month = date.month0() as usize;
    match (lang, days_ahead) {
        (Lang::En, 0) => format!("today {at}"),
        (Lang::En, 1) => format!("tomorrow {at}"),
        (Lang::En, 2..=6) => format!("on {} {at}", date.format("%A")),
        (Lang::En, _) => format!("on {} {at}", date.format("%B %-d")),
        (Lang::PtBr, 0) => format!("hoje {at}"),
        (Lang::PtBr, 1) => format!("amanhã {at}"),
        (Lang::PtBr, 2..=6) => {
            // Sábado and domingo are masculine: "no sábado", but "na segunda-feira".
            let article = if wd >= 5 { "no" } else { "na" };
            format!("{article} {} {at}", PT_WEEKDAYS[wd])
        }
        (Lang::PtBr, _) => format!("em {} de {} {at}", date.day(), PT_MONTHS[month]),
        (Lang::FrCa, 0) => format!("aujourd'hui {at}"),
        (Lang::FrCa, 1) => format!("demain {at}"),
        (Lang::FrCa, 2..=6) => format!("{} {at}", FR_WEEKDAYS[wd]),
        (Lang::FrCa, _) => format!("le {} {} {at}", date.day(), FR_MONTHS[month]),
    }
}

/// The briefing's opening: "Good morning. It's 7 AM on Tuesday, December 8."
pub fn briefing_greeting<Tz: TimeZone>(lang: Lang, now: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let (h, m) = (now.hour() as u8, now.minute() as u8);
    let wd = now.weekday().num_days_from_monday() as usize;
    let month = now.month0() as usize;
    match lang {
        Lang::En => {
            let greeting = match h {
                0..=11 => "Good morning",
                12..=17 => "Good afternoon",
                _ => "Good evening",
            };
            format!(
                "{greeting}. It's {} on {}.",
                clock_time(lang, h, m),
                now.format("%A, %B %-d")
            )
        }
        Lang::PtBr => {
            let greeting = match h {
                0..=11 => "Bom dia",
                12..=17 => "Boa tarde",
                _ => "Boa noite",
            };
            let verb = if matches!(h, 0 | 1 | 12) {
                "É"
            } else {
                "São"
            };
            let day = match now.day() {
                1 => "primeiro".to_string(),
                d => d.to_string(),
            };
            format!(
                "{greeting}. {verb} {}, {}, {day} de {}.",
                clock_time(lang, h, m),
                PT_WEEKDAYS[wd],
                PT_MONTHS[month]
            )
        }
        Lang::FrCa => {
            let greeting = match h {
                0..=17 => "Bonjour",
                _ => "Bonsoir",
            };
            let day = match now.day() {
                1 => "premier".to_string(),
                d => d.to_string(),
            };
            format!(
                "{greeting}. Il est {}, {} le {day} {}.",
                clock_time(lang, h, m),
                FR_WEEKDAYS[wd],
                FR_MONTHS[month]
            )
        }
    }
}

/// One calendar item in the briefing: "Dentist at 9:30 AM" (all-day items: the title).
pub fn briefing_event(lang: Lang, summary: &str, at: Option<(u8, u8)>) -> String {
    match at {
        None => summary.to_string(),
        Some((h, m)) => format!("{summary} {}", at_clock_time(lang, h, m)),
    }
}

/// "a, b, and c" / "a, b e c" / "a, b et c".
fn spoken_list(lang: Lang, items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => match lang {
            Lang::En => format!("{}, and {last}", init.join(", ")),
            Lang::PtBr => format!("{} e {last}", init.join(", ")),
            Lang::FrCa => format!("{} et {last}", init.join(", ")),
        },
    }
}

/// "On the calendar today: Dentist at 9:30 AM, and Swim at 4 PM." (`None` when empty).
pub fn briefing_calendar(lang: Lang, items: &[String]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let list = spoken_list(lang, items);
    Some(match lang {
        Lang::En => format!("On the calendar today: {list}."),
        Lang::PtBr => format!("Na agenda de hoje: {list}."),
        Lang::FrCa => format!("À l'agenda aujourd'hui: {list}."),
    })
}

/// "You have one timer running." (`None` for none).
pub fn briefing_timers(lang: Lang, n: usize) -> Option<String> {
    Some(match (lang, n) {
        (_, 0) => return None,
        (Lang::En, 1) => "You have one timer running.".to_string(),
        (Lang::En, n) => format!("You have {n} timers running."),
        (Lang::PtBr, 1) => "Você tem um temporizador ativo.".to_string(),
        (Lang::PtBr, n) => format!("Você tem {n} temporizadores ativos."),
        (Lang::FrCa, 1) => "Vous avez une minuterie en cours.".to_string(),
        (Lang::FrCa, n) => format!("Vous avez {n} minuteries en cours."),
    })
}

/// One alarm still to come today: "the gym alarm at 5:30 PM" / "an alarm at 5:30 PM".
pub fn briefing_alarm_today(lang: Lang, label: &str, hour: u8, minute: u8) -> String {
    let at = at_clock_time(lang, hour, minute);
    let label = label.trim();
    match (lang, label.is_empty()) {
        (Lang::En, true) => format!("an alarm {at}"),
        (Lang::En, false) => format!("the {label} alarm {at}"),
        (Lang::PtBr, true) => format!("um alarme {at}"),
        (Lang::PtBr, false) => format!("o alarme {label} {at}"),
        (Lang::FrCa, true) => format!("une alarme {at}"),
        (Lang::FrCa, false) => format!("l'alarme {label} {at}"),
    }
}

/// "Later today: the gym alarm at 5:30 PM." (`items` from [`briefing_alarm_today`]).
pub fn briefing_alarms_later(lang: Lang, items: &[String]) -> String {
    let list = items.join(", ");
    match lang {
        Lang::En => format!("Later today: {list}."),
        Lang::PtBr => format!("Mais tarde hoje: {list}."),
        Lang::FrCa => format!("Plus tard aujourd'hui: {list}."),
    }
}

/// "Your next alarm is tomorrow at 6:45 AM." (`when` from [`alarm_when`]).
pub fn briefing_next_alarm(lang: Lang, when: &str) -> String {
    match lang {
        Lang::En => format!("Your next alarm is {when}."),
        Lang::PtBr => format!("Seu próximo alarme é {when}."),
        Lang::FrCa => format!("Votre prochaine alarme est {when}."),
    }
}

// ---------------------------------------------------------------- clock

/// "It's 3:45 PM." / "São 15 horas e 45 minutos."
pub fn time_now<Tz: TimeZone>(lang: Lang, now: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match lang {
        Lang::En => format!("It's {}.", now.format("%-I:%M %p")),
        Lang::PtBr => {
            let (h, m) = (now.hour(), now.minute());
            let hours = match h {
                0 => "meia-noite".to_string(),
                1 => "uma hora".to_string(),
                2 => "duas horas".to_string(),
                12 => "meio-dia".to_string(),
                21 => "vinte e uma horas".to_string(),
                22 => "vinte e duas horas".to_string(),
                n => format!("{n} horas"),
            };
            // "É meia-noite / meio-dia / uma hora", otherwise plural "São …".
            let verb = if matches!(h, 0 | 1 | 12) {
                "É"
            } else {
                "São"
            };
            match m {
                0 => format!("{verb} {hours}."),
                1 => format!("{verb} {hours} e um minuto."),
                n => format!("{verb} {hours} e {n} minutos."),
            }
        }
        Lang::FrCa => {
            let (h, m) = (now.hour(), now.minute());
            // Digits elsewhere (espeak reads them as French cardinals); only the special
            // noons/midnights and the feminine `1 heure` are spelled.
            let hours = match h {
                0 => "minuit".to_string(),
                12 => "midi".to_string(),
                1 => "une heure".to_string(),
                n => format!("{n} heures"),
            };
            match m {
                0 => format!("Il est {hours}."),
                1 => format!("Il est {hours} une minute."),
                n => format!("Il est {hours} {n} minutes."),
            }
        }
    }
}

const PT_WEEKDAYS: [&str; 7] = [
    "segunda-feira",
    "terça-feira",
    "quarta-feira",
    "quinta-feira",
    "sexta-feira",
    "sábado",
    "domingo",
];

const PT_MONTHS: [&str; 12] = [
    "janeiro",
    "fevereiro",
    "março",
    "abril",
    "maio",
    "junho",
    "julho",
    "agosto",
    "setembro",
    "outubro",
    "novembro",
    "dezembro",
];

const FR_WEEKDAYS: [&str; 7] = [
    "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche",
];

const FR_MONTHS: [&str; 12] = [
    "janvier",
    "février",
    "mars",
    "avril",
    "mai",
    "juin",
    "juillet",
    "août",
    "septembre",
    "octobre",
    "novembre",
    "décembre",
];

/// "Today is Monday, October 19." / "Hoje é segunda-feira, 19 de outubro."
pub fn date_today<Tz: TimeZone>(lang: Lang, now: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match lang {
        Lang::En => format!("Today is {}.", now.format("%A, %B %-d")),
        Lang::PtBr => {
            let wd = PT_WEEKDAYS[now.weekday().num_days_from_monday() as usize];
            let month = PT_MONTHS[now.month0() as usize];
            let day = match now.day() {
                1 => "primeiro".to_string(),
                d => d.to_string(),
            };
            format!("Hoje é {wd}, {day} de {month}.")
        }
        Lang::FrCa => {
            let wd = FR_WEEKDAYS[now.weekday().num_days_from_monday() as usize];
            let month = FR_MONTHS[now.month0() as usize];
            // Canadian French keeps the "jour le quantième" turn of phrase; the first of
            // the month is "le premier", other days are ordinary cardinals.
            let day = match now.day() {
                1 => "premier".to_string(),
                d => d.to_string(),
            };
            format!("Aujourd'hui, c'est {wd} le {day} {month}.")
        }
    }
}

// ---------------------------------------------------------------- weather

/// A WMO weather-code description in `lang`. The English table is the one the display
/// frame carries (`crate::weather::weather_description`); Portuguese is used only for
/// speech — the weather screen stays English (owner decision).
pub fn weather_description(lang: Lang, code: i32) -> &'static str {
    match lang {
        Lang::En => crate::weather::weather_description(code),
        Lang::PtBr => match code {
            0 => "céu limpo",
            1 => "predominantemente limpo",
            2 => "parcialmente nublado",
            3 => "nublado",
            45 | 48 => "neblina",
            51 | 53 | 55 => "garoa",
            56 | 57 => "garoa congelante",
            61 => "chuva fraca",
            63 => "chuva",
            65 => "chuva forte",
            66 | 67 => "chuva congelante",
            71 => "neve fraca",
            73 => "neve",
            75 => "neve forte",
            77 => "grãos de neve",
            80 | 81 => "pancadas de chuva",
            82 => "pancadas de chuva forte",
            85 | 86 => "pancadas de neve",
            95 => "tempestade",
            96 | 99 => "tempestade com granizo",
            _ => "condições desconhecidas",
        },
        Lang::FrCa => match code {
            0 => "ciel dégagé",
            1 => "généralement dégagé",
            2 => "partiellement nuageux",
            3 => "nuageux",
            45 | 48 => "brouillard",
            51 | 53 | 55 => "bruine",
            56 | 57 => "bruine verglaçante",
            61 => "pluie faible",
            63 => "pluie",
            65 => "forte pluie",
            66 | 67 => "pluie verglaçante",
            71 => "neige faible",
            73 => "neige",
            75 => "neige abondante",
            77 => "grains de neige",
            80 | 81 => "averses de pluie",
            82 => "fortes averses de pluie",
            85 | 86 => "averses de neige",
            95 => "orage",
            96 | 99 => "orage avec grêle",
            _ => "conditions inconnues",
        },
    }
}

/// The System-1 weather fast path's one-line summary.
pub fn weather_summary(lang: Lang, report: &crate::weather::WeatherReport) -> String {
    let c = &report.current;
    match lang {
        Lang::En => {
            let deg = if report.units == "imperial" {
                "°F"
            } else {
                "°C"
            };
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
        Lang::PtBr => {
            let unit = if report.units == "imperial" {
                " Fahrenheit"
            } else {
                ""
            };
            let desc = weather_description(lang, c.weather_code);
            let desc = capitalize(desc);
            format!(
                "{desc}, fazendo {} graus{unit} em {}. A máxima hoje é de {} graus e a mínima \
                 de {}.",
                c.temp, report.location_label, c.high, c.low
            )
        }
        Lang::FrCa => {
            let unit = if report.units == "imperial" {
                " Fahrenheit"
            } else {
                ""
            };
            let desc = capitalize(weather_description(lang, c.weather_code));
            format!(
                "{desc}, il fait {} degrés{unit} à {}. Le maximum aujourd'hui est de {} degrés \
                 et le minimum de {}.",
                c.temp, report.location_label, c.high, c.low
            )
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------- memory commands

/// Confirmation for "remember …".
pub fn remembered(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Okay, I'll remember that.",
        Lang::PtBr => "Tudo bem, vou lembrar disso.",
        Lang::FrCa => "D'accord, je vais m'en souvenir.",
    }
}

/// Confirmation for "forget …" that deleted something.
pub fn forgotten(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Okay, I've forgotten that.",
        Lang::PtBr => "Tudo bem, esqueci isso.",
        Lang::FrCa => "D'accord, j'ai oublié ça.",
    }
}

/// "forget <topic>" matched nothing.
pub fn nothing_matched(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "I didn't have anything about that.",
        Lang::PtBr => "Eu não tinha nada sobre isso.",
        Lang::FrCa => "Je n'avais rien à ce sujet.",
    }
}

/// "forget that" with nothing stored.
pub fn nothing_to_forget(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "There was nothing to forget.",
        Lang::PtBr => "Não havia nada para esquecer.",
        Lang::FrCa => "Il n'y avait rien à oublier.",
    }
}

/// The stored fact for "my name is X" — stored in the language it was said.
pub fn name_fact(lang: Lang, name: &str) -> String {
    match lang {
        Lang::En => format!("The user's name is {name}"),
        Lang::PtBr => format!("O nome do usuário é {name}"),
        Lang::FrCa => format!("Le nom de l'utilisateur est {name}"),
    }
}

/// The pointer to guided enrollment.
fn enroll_hint(lang: Lang) -> &'static str {
    match lang {
        Lang::En => {
            "On the display, go to Settings, People, Add a voice, and pick your name so I'll \
             recognise you."
        }
        Lang::PtBr => {
            "Na tela, vá em Settings, People, Add a voice, e escolha o seu nome para eu \
             reconhecer você."
        }
        Lang::FrCa => {
            "Sur l'écran, allez dans Settings, People, Add a voice, et choisissez votre nom \
             pour que je vous reconnaisse."
        }
    }
}

/// The replies of the "my name is X" voice-naming flow.
#[derive(Debug, Clone, Copy)]
pub enum NameReply<'a> {
    /// The voice wasn't confidently identified.
    UnknownVoice { display: &'a str },
    /// The voice already has this name.
    AlreadyKnown { known: &'a str },
    /// The voice already has a different name.
    KnownAsOther { known: &'a str },
    /// The spoken name isn't in the household roster.
    NotInHousehold { display: &'a str },
    /// Another voiceprint already has the name.
    NameTaken { name: &'a str },
    /// Named.
    Named { name: &'a str },
}

/// Speak a [`NameReply`].
pub fn name_reply(lang: Lang, r: NameReply<'_>) -> String {
    let hint = enroll_hint(lang);
    match (lang, r) {
        (Lang::En, NameReply::UnknownVoice { display }) => {
            format!("Nice to meet you, {display}. I don't know your voice yet. {hint}")
        }
        (Lang::En, NameReply::AlreadyKnown { known }) => format!("Yes, I know. Hi, {known}!"),
        (Lang::En, NameReply::KnownAsOther { known }) => format!(
            "I know your voice as {known}. If that's wrong, you can rename it under Settings, \
             People on the display."
        ),
        (Lang::En, NameReply::NotInHousehold { display }) => format!(
            "Nice to meet you, {display}. I couldn't find you in the household list. {hint}"
        ),
        (Lang::En, NameReply::NameTaken { name }) => format!(
            "I already know a {name} with a different voice, so I won't change anything yet. \
             {name}, you can add more voice samples under Settings, People on the display."
        ),
        (Lang::En, NameReply::Named { name }) => format!("Nice to meet you, {name}!"),
        (Lang::PtBr, NameReply::UnknownVoice { display }) => {
            format!("Prazer em conhecer você, {display}. Ainda não conheço a sua voz. {hint}")
        }
        (Lang::PtBr, NameReply::AlreadyKnown { known }) => format!("Sim, eu sei. Oi, {known}!"),
        (Lang::PtBr, NameReply::KnownAsOther { known }) => format!(
            "Eu conheço a sua voz como {known}. Se estiver errado, você pode mudar o nome em \
             Settings, People na tela."
        ),
        (Lang::PtBr, NameReply::NotInHousehold { display }) => format!(
            "Prazer em conhecer você, {display}. Não encontrei você na lista da casa. {hint}"
        ),
        (Lang::PtBr, NameReply::NameTaken { name }) => format!(
            "Eu já conheço alguém chamado {name} com outra voz, então não vou mudar nada por \
             enquanto. {name}, você pode adicionar mais amostras de voz em Settings, People na \
             tela."
        ),
        (Lang::PtBr, NameReply::Named { name }) => format!("Prazer em conhecer você, {name}!"),
        (Lang::FrCa, NameReply::UnknownVoice { display }) => {
            format!("Quel plaisir de vous rencontrer, {display}. Je ne connais pas encore votre voix. {hint}")
        }
        (Lang::FrCa, NameReply::AlreadyKnown { known }) => {
            format!("Oui, je sais. Bonjour, {known}!")
        }
        (Lang::FrCa, NameReply::KnownAsOther { known }) => format!(
            "Je reconnais votre voix comme étant {known}. Si c'est faux, vous pouvez la renommer \
             dans Settings, People sur l'écran."
        ),
        (Lang::FrCa, NameReply::NotInHousehold { display }) => format!(
            "Quel plaisir de vous rencontrer, {display}. Je ne vous ai pas trouvé dans la liste \
             de la maison. {hint}"
        ),
        (Lang::FrCa, NameReply::NameTaken { name }) => format!(
            "Je connais déjà quelqu'un qui s'appelle {name} avec une voix différente, alors je ne \
             change rien pour l'instant. {name}, vous pouvez ajouter d'autres échantillons de \
             voix dans Settings, People sur l'écran."
        ),
        (Lang::FrCa, NameReply::Named { name }) => {
            format!("Quel plaisir de vous rencontrer, {name}!")
        }
    }
}

/// The answer to "who am I?", from the voiceprint resolution (never memory text).
pub fn who_am_i(lang: Lang, resolution: SpeakerResolution, name: Option<&str>) -> String {
    use SpeakerResolution::*;
    match lang {
        Lang::En => {
            let enroll = "To teach me, go to Settings, People, Add a voice on the display.";
            match (resolution, name) {
                (Identified, Some(n)) => format!("You're {n}."),
                (Tentative, Some(n)) => format!("I think you're {n}, but I'm not completely sure."),
                (Identified, None) => {
                    format!("I recognise your voice, but I don't know your name yet. {enroll}")
                }
                (Tentative, None) => format!("I'm not sure who you are yet. {enroll}"),
                (New | Unknown, _) => format!("I don't recognise your voice yet. {enroll}"),
            }
        }
        Lang::PtBr => {
            let enroll = "Para me ensinar, vá em Settings, People, Add a voice na tela.";
            match (resolution, name) {
                (Identified, Some(n)) => format!("Você é {n}."),
                (Tentative, Some(n)) => {
                    format!("Acho que você é {n}, mas não tenho certeza absoluta.")
                }
                (Identified, None) => {
                    format!("Eu reconheço a sua voz, mas ainda não sei o seu nome. {enroll}")
                }
                (Tentative, None) => format!("Ainda não tenho certeza de quem você é. {enroll}"),
                (New | Unknown, _) => format!("Ainda não reconheço a sua voz. {enroll}"),
            }
        }
        Lang::FrCa => {
            let enroll = "Pour m'apprendre, allez dans Settings, People, Add a voice sur l'écran.";
            match (resolution, name) {
                (Identified, Some(n)) => format!("Vous êtes {n}."),
                (Tentative, Some(n)) => {
                    format!("Je pense que vous êtes {n}, mais je n'en ai pas la certitude.")
                }
                (Identified, None) => {
                    format!("Je reconnais votre voix, mais je ne connais pas encore votre nom. {enroll}")
                }
                (Tentative, None) => {
                    format!("Je ne sais pas encore avec certitude qui vous êtes. {enroll}")
                }
                (New | Unknown, _) => format!("Je ne reconnais pas encore votre voix. {enroll}"),
            }
        }
    }
}

// ---------------------------------------------------------------- personality

/// The personality-switch confirmations. `label` = the new personality's display label;
/// `None` = back to normal.
pub fn personality_set(lang: Lang, label: Option<&str>) -> String {
    match (lang, label) {
        (Lang::En, Some(l)) => format!("Okay, I'll talk in my {l} voice from now on."),
        (Lang::En, None) => "Okay, back to my normal voice.".to_string(),
        (Lang::PtBr, Some(l)) => format!("Tudo bem, a partir de agora vou falar no modo {l}."),
        (Lang::PtBr, None) => "Tudo bem, voltei para a minha voz normal.".to_string(),
        (Lang::FrCa, Some(l)) => {
            format!("D'accord, à partir de maintenant je vais parler sur le mode {l}.")
        }
        (Lang::FrCa, None) => "D'accord, je reviens à ma voix normale.".to_string(),
    }
}

/// The personality name didn't match the catalog.
pub fn personality_unknown(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Sorry, I don't have a personality by that name.",
        Lang::PtBr => "Desculpe, não tenho uma personalidade com esse nome.",
        Lang::FrCa => "Pardon, je n'ai pas de personnalité portant ce nom.",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn briefing_phrases_in_every_language() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(); // a Friday
        assert_eq!(alarm_when(Lang::En, 1, d, 6, 45), "tomorrow at 6:45 AM");
        assert_eq!(alarm_when(Lang::En, 3, d, 7, 0), "on Friday at 7 AM");
        assert_eq!(
            alarm_when(Lang::PtBr, 1, d, 6, 45),
            "amanhã às 6 horas e 45"
        );
        assert_eq!(
            alarm_when(Lang::PtBr, 3, d, 7, 0),
            "na sexta-feira às 7 horas"
        );
        assert_eq!(
            alarm_when(Lang::PtBr, 9, d, 12, 0),
            "em 11 de dezembro ao meio-dia"
        );
        assert_eq!(alarm_when(Lang::FrCa, 1, d, 6, 45), "demain à 6 heures 45");
        assert_eq!(
            alarm_when(Lang::FrCa, 9, d, 1, 0),
            "le 11 décembre à une heure"
        );
        assert_eq!(
            briefing_calendar(Lang::PtBr, &["Dentista".into(), "Natação".into()]).unwrap(),
            "Na agenda de hoje: Dentista e Natação."
        );
        assert_eq!(
            briefing_timers(Lang::FrCa, 2).unwrap(),
            "Vous avez 2 minuteries en cours."
        );
        assert!(briefing_timers(Lang::En, 0).is_none());
        assert_eq!(
            briefing_alarm_today(Lang::PtBr, "academia", 17, 30),
            "o alarme academia às 17 horas e 30"
        );
        assert_eq!(
            briefing_next_alarm(Lang::FrCa, "demain à 6 heures 45"),
            "Votre prochaine alarme est demain à 6 heures 45."
        );
        let morning = at(2026, 12, 8, 7, 0);
        assert_eq!(
            briefing_greeting(Lang::En, &morning),
            "Good morning. It's 7 AM on Tuesday, December 8."
        );
        assert_eq!(
            briefing_greeting(Lang::PtBr, &morning),
            "Bom dia. São 7 horas, terça-feira, 8 de dezembro."
        );
        assert_eq!(
            briefing_greeting(Lang::FrCa, &morning),
            "Bonjour. Il est 7 heures, mardi le 8 décembre."
        );
    }

    use super::*;
    use chrono::FixedOffset;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
    }

    #[test]
    fn english_strings_are_unchanged() {
        assert_eq!(okay(Lang::En), "Okay.");
        assert_eq!(timer_set(Lang::En, 600), "Timer set for 10 minutes.");
        assert_eq!(
            timers_cancelled(Lang::En, true),
            "Okay, I've cancelled your timers."
        );
        assert_eq!(
            timer_remaining(Lang::En, Some(90)),
            "You have 1 minute 30 seconds left."
        );
        assert_eq!(
            timer_remaining(Lang::En, Some(0)),
            "Your timer is just about up."
        );
        assert_eq!(
            timer_adjusted(Lang::En, true, 300),
            "Added 5 minutes to your timer."
        );
        assert_eq!(
            timer_adjusted(Lang::En, false, 60),
            "Took 1 minute off your timer."
        );
        assert_eq!(
            time_now(Lang::En, &at(2026, 10, 19, 15, 45)),
            "It's 3:45 PM."
        );
        assert_eq!(
            date_today(Lang::En, &at(2026, 10, 19, 15, 45)),
            "Today is Monday, October 19."
        );
        assert_eq!(remembered(Lang::En), "Okay, I'll remember that.");
        assert_eq!(name_fact(Lang::En, "Sam"), "The user's name is Sam");
        assert_eq!(
            who_am_i(Lang::En, SpeakerResolution::Identified, Some("Sam")),
            "You're Sam."
        );
        assert_eq!(
            personality_set(Lang::En, Some("gangster")),
            "Okay, I'll talk in my gangster voice from now on."
        );
        // The English duration is exactly the shared timer humanizer.
        for s in [0, 1, 59, 60, 61, 90, 3600, 3661, 5400, 86_400] {
            assert_eq!(
                duration(Lang::En, s),
                crate::speech::duration(s as f64, crate::speech::DurationStyle::Exact)
            );
        }
    }

    #[test]
    fn portuguese_durations_agree_in_gender_and_number() {
        assert_eq!(duration(Lang::PtBr, 600), "10 minutos");
        assert_eq!(duration(Lang::PtBr, 60), "um minuto");
        assert_eq!(duration(Lang::PtBr, 3600), "uma hora");
        assert_eq!(duration(Lang::PtBr, 7200), "duas horas");
        assert_eq!(duration(Lang::PtBr, 5400), "uma hora e 30 minutos");
        assert_eq!(
            duration(Lang::PtBr, 3661),
            "uma hora, um minuto e um segundo"
        );
        assert_eq!(duration(Lang::PtBr, 0), "0 segundos");
        assert_eq!(timer_remaining(Lang::PtBr, Some(60)), "Falta um minuto.");
        assert_eq!(timer_remaining(Lang::PtBr, Some(600)), "Faltam 10 minutos.");
        assert_eq!(timer_set(Lang::PtBr, 600), "Timer de 10 minutos iniciado.");
    }

    #[test]
    fn portuguese_clock_reads_naturally() {
        assert_eq!(
            time_now(Lang::PtBr, &at(2026, 10, 19, 15, 45)),
            "São 15 horas e 45 minutos."
        );
        assert_eq!(
            time_now(Lang::PtBr, &at(2026, 10, 19, 13, 0)),
            "São 13 horas."
        );
        assert_eq!(
            time_now(Lang::PtBr, &at(2026, 10, 19, 1, 1)),
            "É uma hora e um minuto."
        );
        assert_eq!(
            time_now(Lang::PtBr, &at(2026, 10, 19, 12, 0)),
            "É meio-dia."
        );
        assert_eq!(
            time_now(Lang::PtBr, &at(2026, 10, 19, 21, 5)),
            "São vinte e uma horas e 5 minutos."
        );
        assert_eq!(
            date_today(Lang::PtBr, &at(2026, 10, 19, 9, 0)),
            "Hoje é segunda-feira, 19 de outubro."
        );
        assert_eq!(
            date_today(Lang::PtBr, &at(2026, 3, 1, 9, 0)),
            "Hoje é domingo, primeiro de março."
        );
    }

    #[test]
    fn french_strings_render_naturally() {
        assert_eq!(okay(Lang::FrCa), "D'accord.");
        assert_eq!(duration(Lang::FrCa, 600), "10 minutes");
        assert_eq!(duration(Lang::FrCa, 60), "une minute");
        assert_eq!(duration(Lang::FrCa, 3600), "une heure");
        assert_eq!(duration(Lang::FrCa, 7200), "2 heures");
        assert_eq!(duration(Lang::FrCa, 5400), "une heure et 30 minutes");
        assert_eq!(
            duration(Lang::FrCa, 3661),
            "une heure, une minute et une seconde"
        );
        assert_eq!(
            timer_set(Lang::FrCa, 600),
            "Minuterie réglée pour 10 minutes."
        );
        assert_eq!(
            timer_remaining(Lang::FrCa, Some(60)),
            "Il reste une minute."
        );
        assert_eq!(
            timers_cancelled(Lang::FrCa, false),
            "D'accord, j'ai annulé votre minuterie."
        );
        assert_eq!(
            time_now(Lang::FrCa, &at(2026, 10, 19, 15, 45)),
            "Il est 15 heures 45 minutes."
        );
        assert_eq!(
            time_now(Lang::FrCa, &at(2026, 10, 19, 12, 0)),
            "Il est midi."
        );
        assert_eq!(
            time_now(Lang::FrCa, &at(2026, 10, 19, 1, 0)),
            "Il est une heure."
        );
        assert_eq!(
            date_today(Lang::FrCa, &at(2026, 10, 19, 9, 0)),
            "Aujourd'hui, c'est lundi le 19 octobre."
        );
        assert_eq!(
            date_today(Lang::FrCa, &at(2026, 3, 1, 9, 0)),
            "Aujourd'hui, c'est dimanche le premier mars."
        );
        assert_eq!(remembered(Lang::FrCa), "D'accord, je vais m'en souvenir.");
        assert_eq!(
            name_fact(Lang::FrCa, "Sam"),
            "Le nom de l'utilisateur est Sam"
        );
        assert_eq!(
            who_am_i(Lang::FrCa, SpeakerResolution::Identified, Some("Sam")),
            "Vous êtes Sam."
        );
        // Every WMO code has a French description.
        for code in [
            0, 1, 2, 3, 45, 51, 56, 61, 63, 65, 66, 71, 73, 75, 77, 80, 82, 85, 95, 96,
        ] {
            assert_ne!(
                weather_description(Lang::FrCa, code),
                "conditions inconnues"
            );
        }
    }

    #[test]
    fn weather_descriptions_cover_the_english_table() {
        for code in [
            0, 1, 2, 3, 45, 51, 56, 61, 63, 65, 66, 71, 73, 75, 77, 80, 82, 85, 95, 96,
        ] {
            assert_ne!(
                weather_description(Lang::PtBr, code),
                "condições desconhecidas"
            );
            assert_eq!(
                weather_description(Lang::En, code),
                crate::weather::weather_description(code)
            );
        }
    }
}

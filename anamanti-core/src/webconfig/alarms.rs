//! The admin console's **Alarms & timers** card (Music & Devices page, issue #212):
//! every alarm and timer in the house, with add / switch on-off / delete for alarms.
//! The same [`crate::timer::TimerService`] the voice tools and the displays use, so a
//! change here reaches every display on its timers channel at once.

use serde_json::{json, Value};

use super::fail;
use crate::settings::SharedSettings;
use crate::wyoming::protocol::alarm::days;
use crate::wyoming::protocol::SharedAlarm;

/// `GET /alarms.json` — `{ok, alarms:[…], timers:{…}, displays:[{device_id, name, room}]}`.
pub(super) fn alarms_status_json(settings: &SharedSettings) -> String {
    let timers = settings.timers();
    let now = crate::timer::now_ms();
    let displays: Vec<Value> = timers
        .known_displays()
        .into_iter()
        .map(
            |(device_id, name, room)| json!({ "device_id": device_id, "name": name, "room": room }),
        )
        .collect();
    json!({
        "ok": true,
        "alarms": timers.alarms_json(now as i64),
        "timers": timers.to_json(now),
        "displays": displays,
    })
    .to_string()
}

/// `POST /alarms/save` — add (`id` 0/absent) or change an alarm. Body: `{id?, time
/// ("HH:MM") | hour+minute, repeat (text) | days (mask), date?, label?, enabled?, sound?,
/// gentle?, sunrise?, briefing?, snooze_mins?, device_id}`. A change to an existing
/// alarm only needs `id` plus the fields that change.
pub(super) fn alarms_save_json(settings: &SharedSettings, data: &Value) -> String {
    let timers = settings.timers();
    let now = crate::timer::now_ms() as i64;
    let id = data.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
    let mut alarm = match id {
        0 => SharedAlarm::new(0, 7, 0, 0, now),
        id => match timers.alarms(now).into_iter().find(|a| a.id == id) {
            Some(a) => a,
            None => return fail("That alarm no longer exists."),
        },
    };
    if let Some(t) = data.get("time").and_then(Value::as_str) {
        match crate::timer::alarm::parse_clock(t) {
            Some((h, m)) => {
                alarm.hour = h;
                alarm.minute = m;
            }
            None => return fail(format!("\"{t}\" isn't a time of day")),
        }
    }
    if let Some(h) = data.get("hour").and_then(Value::as_u64) {
        alarm.hour = h.min(255) as u8;
    }
    if let Some(m) = data.get("minute").and_then(Value::as_u64) {
        alarm.minute = m.min(255) as u8;
    }
    if let Some(r) = data.get("repeat").and_then(Value::as_str) {
        match days::parse(r) {
            Some(mask) => alarm.days = mask,
            None => return fail(format!("\"{r}\" isn't a repeat (once, daily, weekdays…)")),
        }
    }
    if let Some(mask) = data.get("days").and_then(Value::as_u64) {
        alarm.days = (mask & u64::from(days::DAILY)) as u8;
    }
    let text = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
    let flag = |k: &str| data.get(k).and_then(Value::as_bool);
    if let Some(v) = text("date") {
        alarm.date = v;
    }
    if let Some(v) = text("label") {
        alarm.label = v;
    }
    if let Some(v) = text("sound") {
        alarm.sound = v;
    }
    if let Some(v) = text("device_id").filter(|v| !v.trim().is_empty()) {
        alarm.device_id = v;
    }
    if let Some(v) = flag("enabled") {
        alarm.enabled = v;
    }
    if let Some(v) = flag("gentle") {
        alarm.gentle = v;
    }
    if let Some(v) = flag("sunrise") {
        alarm.sunrise = v;
    }
    if let Some(v) = flag("briefing") {
        alarm.briefing = v;
    }
    if let Some(v) = data.get("snooze_mins").and_then(Value::as_u64) {
        alarm.snooze_mins = v.min(u64::from(u32::MAX)) as u32;
    }
    let device = alarm.device_id.clone();
    match timers.save_alarm(alarm, &device, now) {
        Ok(a) => json!({
            "ok": true,
            "id": a.id,
            "message": format!("Saved the {}.", crate::timer::alarm::describe_alarm(&a)),
        })
        .to_string(),
        Err(msg) => fail(msg),
    }
}

/// `POST /alarms/delete` — `{id}`.
pub(super) fn alarms_delete_json(settings: &SharedSettings, data: &Value) -> String {
    let id = data.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
    if settings.timers().delete_alarms(&[id]).is_empty() {
        fail("That alarm no longer exists.")
    } else {
        json!({ "ok": true, "message": "Deleted the alarm." }).to_string()
    }
}

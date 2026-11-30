//! Voice → Custom wake words (`/voice#wakeword`): the household's trained wake
//! words, training progress, and the choice every display follows. The displays'
//! Settings → Wake word wizard does the recording; this is the Mac-side overview.

use serde_json::{json, Value};

use super::str_field;
use crate::app::AppServices;

pub(super) fn wakeword_status_json(services: &AppServices) -> String {
    match &services.wakeword {
        Some(studio) => {
            let mut v = studio.status_json();
            v["ok"] = json!(true);
            v["enabled"] = json!(true);
            v.to_string()
        }
        None => json!({ "ok": true, "enabled": false }).to_string(),
    }
}

/// `{action: "train" | "cancel" | "activate" | "builtin" | "delete", id}`, or
/// `{action: "extra_download", accepted}` / `"extra_cancel"` / `"extra_delete"` for
/// the optional training data.
pub(super) fn wakeword_action_json(services: &AppServices, data: &Value) -> String {
    let Some(studio) = &services.wakeword else {
        return json!({ "ok": false, "error": "Custom wake words are turned off." }).to_string();
    };
    let id = str_field(data, "id").unwrap_or_default();
    let result = match str_field(data, "action").as_deref() {
        Some("train") => studio.train(&id).map(|_| ()),
        Some("cancel") => studio.cancel(&id).map(|_| ()),
        Some("activate") => studio.activate(Some(&id)),
        Some("builtin") => studio.activate(None),
        Some("delete") => studio.delete(&id),
        Some("extra_download") => studio.start_extra_download(
            data.get("accepted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        Some("extra_cancel") => {
            studio.cancel_extra_download();
            Ok(())
        }
        Some("extra_delete") => studio.delete_extra_data(),
        other => Err(anyhow::anyhow!("unknown action {other:?}")),
    };
    match result {
        Ok(()) => wakeword_status_json(services),
        Err(e) => json!({ "ok": false, "error": format!("{e:#}") }).to_string(),
    }
}

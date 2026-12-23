//! Roads one user has turned down. The server adds them to every later route, so a refusal does
//! not depend on the model repeating it.

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::executor::road_match::same_road;

/// Oldest refusals are forgotten beyond this.
const MAX_REFUSED: usize = 20;

#[derive(Default)]
pub(super) struct RefusedRoads(Mutex<Vec<String>>);

impl RefusedRoads {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn list(&self) -> Vec<String> {
        self.lock().clone()
    }

    /// A throw-away copy, for working out a route without changing the list.
    pub(super) fn copy(&self) -> Self {
        Self(Mutex::new(self.list()))
    }

    pub(super) fn clear(&self) {
        self.lock().clear();
    }

    /// Updates the list from one `execute` call, then writes it into the call's `avoid_places`.
    /// `allow_places`, and roads asked for in `via_roads`, lift a refusal.
    pub(super) fn apply(&self, args: &mut Value, near: (f64, f64)) {
        let Some(args) = args.as_object_mut() else { return };
        let names = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        };
        let mut allowed = names(args.remove("allow_places").as_ref());
        allowed.extend(names(args.get("via_roads")));

        let mut refused = self.lock();
        refused.retain(|r| !allowed.iter().any(|a| same_road(r, a, near)));
        for road in names(args.get("avoid_places")) {
            if !refused.iter().any(|r| same_road(r, &road, near)) {
                refused.push(road);
            }
        }
        let surplus = refused.len().saturating_sub(MAX_REFUSED);
        refused.drain(..surplus);

        let routes = matches!(
            args.get("action").and_then(Value::as_str),
            Some("route" | "eta" | "search_corridor")
        );
        if routes && !refused.is_empty() {
            args.insert("avoid_places".into(), json!(*refused));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANCHI: (f64, f64) = (23.35, 85.33);

    fn apply(list: &RefusedRoads, mut args: Value) -> Value {
        list.apply(&mut args, RANCHI);
        args
    }

    #[test]
    fn refusals_persist_until_lifted() {
        let list = RefusedRoads::default();
        apply(&list, json!({ "action": "route", "avoid_places": ["Main Road"] }));
        let later = apply(&list, json!({ "action": "route" }));
        assert_eq!(later["avoid_places"], json!(["Main Road"]));

        let search = apply(&list, json!({ "action": "search_nearby" }));
        assert!(search.get("avoid_places").is_none());

        // The alias lifts the refusal.
        let lifted = apply(&list, json!({ "action": "route", "allow_places": ["Mahatma Gandhi Road"] }));
        assert!(lifted.get("avoid_places").is_none() && lifted.get("allow_places").is_none());

        apply(&list, json!({ "action": "route", "avoid_places": ["Kadru Road"] }));
        apply(&list, json!({ "action": "route", "via_roads": ["Kadru Road"] }));
        assert!(list.list().is_empty());
    }
}

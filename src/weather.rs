//! Current weather and the daily forecast from a Home Assistant weather entity.

use alloc::{borrow::ToOwned, string::String, vec::Vec};

use jiff::Timestamp;
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Current {
    pub condition: String,
    pub temperature: Option<f64>,
    pub apparent_temperature: Option<f64>,
    pub humidity: Option<f64>,
    pub wind_speed: Option<f64>,
    pub wind_speed_unit: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Day {
    pub timestamp: Timestamp,
    pub condition: String,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub precipitation: Option<f64>,
    pub precipitation_probability: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Weather {
    pub current: Option<Current>,
    pub days: Vec<Day>,
    pub temperature_unit: String,
    pub precipitation_unit: String,
}

/// The weather entity as `subscribe_entities` reports it, kept to merge diffs.
#[derive(Default)]
pub(crate) struct EntityState {
    state: Option<String>,
    attributes: Map<String, Value>,
}

impl EntityState {
    /// Apply one `subscribe_entities` event for `entity_id`.
    pub(crate) fn apply(&mut self, entity_id: &str, event: &Value) {
        let mut merge = |change: &Value, replace: bool| {
            if let Some(state) = change.get("s").and_then(Value::as_str) {
                self.state = Some(state.to_owned());
            }
            if let Some(attributes) = change.get("a").and_then(Value::as_object) {
                if replace {
                    self.attributes.clear();
                }
                self.attributes
                    .extend(attributes.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        };
        if let Some(added) = event.get("a").and_then(|a| a.get(entity_id)) {
            merge(added, true);
        }
        if let Some(diff) = event.get("c").and_then(|c| c.get(entity_id)) {
            if let Some(change) = diff.get("+") {
                merge(change, false);
            }
            if let Some(removed) = diff
                .get("-")
                .and_then(|minus| minus.get("a"))
                .and_then(Value::as_array)
            {
                for key in removed.iter().filter_map(Value::as_str) {
                    self.attributes.remove(key);
                }
            }
        }
        let removed = event
            .get("r")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(entity_id)));
        if removed {
            *self = Self::default();
        }
    }

    pub(crate) fn current(&self) -> Option<Current> {
        let condition = self
            .state
            .as_deref()
            .filter(|state| !matches!(*state, "unavailable" | "unknown" | ""))?
            .to_owned();
        let number = |key: &str| self.attributes.get(key).and_then(Value::as_f64);
        Some(Current {
            condition,
            temperature: number("temperature"),
            apparent_temperature: number("apparent_temperature"),
            humidity: number("humidity"),
            wind_speed: number("wind_speed"),
            wind_speed_unit: self.unit("wind_speed_unit", ""),
        })
    }

    pub(crate) fn unit(&self, key: &str, fallback: &str) -> String {
        self.attributes
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_owned()
    }
}

/// Days from a `weather/subscribe_forecast` event; the UI converts to local dates.
pub(crate) fn parse_forecast(event: &Value) -> Vec<Day> {
    let Some(forecast) = event.get("forecast").and_then(Value::as_array) else {
        return Vec::new();
    };
    forecast
        .iter()
        .filter_map(|entry| {
            let timestamp = entry.get("datetime")?.as_str()?.parse().ok()?;
            let number = |key: &str| entry.get(key).and_then(Value::as_f64);
            Some(Day {
                timestamp,
                condition: entry
                    .get("condition")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                high: number("temperature"),
                low: number("templow"),
                precipitation: number("precipitation"),
                precipitation_probability: number("precipitation_probability"),
            })
        })
        .collect()
}

/// Home Assistant's condition names, for people.
pub(crate) fn condition_label(condition: &str) -> &'static str {
    match condition {
        "clear-night" => "Clear",
        "cloudy" => "Cloudy",
        "exceptional" => "Exceptional",
        "fog" => "Fog",
        "hail" => "Hail",
        "lightning" => "Thunderstorm",
        "lightning-rainy" => "Thunderstorm and rain",
        "partlycloudy" => "Partly cloudy",
        "pouring" => "Heavy rain",
        "rainy" => "Rain",
        "snowy" => "Snow",
        "snowy-rainy" => "Sleet",
        "sunny" => "Sunny",
        "windy" => "Windy",
        "windy-variant" => "Windy and cloudy",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_entity_updates_into_current_conditions() {
        let mut entity = EntityState::default();
        let id = "weather.home";
        entity.apply(
            id,
            &json!({"a": {id: {"s": "rainy", "a": {
            "temperature": 4.5, "temperature_unit": "°C", "humidity": 90,
            "wind_speed": 12.0, "wind_speed_unit": "km/h"}}}}),
        );
        entity.apply(
            id,
            &json!({"c": {id: {"+": {"s": "cloudy", "a": {"temperature": 5.0}}}}}),
        );
        entity.apply(id, &json!({"c": {"weather.other": {"+": {"s": "sunny"}}}}));
        let current = entity.current().unwrap();
        assert_eq!(current.condition, "cloudy");
        assert_eq!(current.temperature, Some(5.0));
        assert_eq!(current.humidity, Some(90.0));
        assert_eq!(current.wind_speed_unit, "km/h");
        assert_eq!(entity.unit("temperature_unit", "°"), "°C");

        entity.apply(id, &json!({"c": {id: {"-": {"a": ["humidity"]}}}}));
        assert_eq!(entity.current().unwrap().humidity, None);
        entity.apply(id, &json!({"r": [id]}));
        assert!(entity.current().is_none());
    }

    #[test]
    fn parses_daily_forecast_entries() {
        let days = parse_forecast(&json!({"type": "daily", "forecast": [
            {"datetime": "2026-12-14T11:00:00+00:00", "condition": "snowy",
             "temperature": 1.5, "templow": -2.0, "precipitation": 3.2},
            {"datetime": "not a date", "condition": "sunny"},
        ]}));
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].condition, "snowy");
        assert_eq!(days[0].high, Some(1.5));
        assert_eq!(days[0].low, Some(-2.0));
        assert_eq!(days[0].precipitation_probability, None);
    }
}

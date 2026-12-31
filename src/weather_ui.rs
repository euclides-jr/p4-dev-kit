use alloc::{format, string::String, vec::Vec};
use core::fmt::Write as _;
use jiff::{civil::Date, tz::TimeZone};
use slint::SharedString;

use crate::{
    home_assistant::{self, Connection},
    weather::{Weather, condition_label},
};

use super::{CurrentWeather, ForecastDay, PlayerScreen};

#[derive(Default)]
pub(super) struct WeatherUi {
    weather: Option<Weather>,
    connection: Option<Connection>,
    today: Option<Date>,
}

impl WeatherUi {
    pub(super) fn update(
        &mut self,
        screen: &PlayerScreen,
        connection: Connection,
        zone: &TimeZone,
        today: Option<Date>,
    ) {
        let update = home_assistant::take_weather();
        if update.is_none() && self.connection == Some(connection) && self.today == today {
            return;
        }
        if let Some(weather) = update {
            self.weather = weather;
        }
        self.connection = Some(connection);
        self.today = today;

        let status = if home_assistant::weather_entity().is_none() {
            "Set HOME_ASSISTANT_WEATHER to a weather entity"
        } else {
            match connection {
                Connection::Unconfigured => "Set HOME_ASSISTANT_TOKEN to connect",
                Connection::Connecting => "Connecting to Home Assistant…",
                Connection::AuthRejected => "Home Assistant rejected the token",
                Connection::Ready | Connection::ControlFailed => "",
            }
        };
        if !status.is_empty() {
            screen.set_weather_status(status.into());
            return;
        }
        let Some(weather) = &self.weather else {
            screen.set_weather_status("Waiting for the weather…".into());
            return;
        };

        let unit = if weather.temperature_unit.is_empty() {
            "°"
        } else {
            &weather.temperature_unit
        };
        if let Some(current) = &weather.current {
            let mut details = String::new();
            if let Some(value) = current.apparent_temperature {
                let _ = writeln!(details, "Feels like {}", degrees(value, unit));
            }
            if let Some(value) = current.humidity {
                let _ = writeln!(details, "Humidity {}%", rounded(value));
            }
            if let Some(value) = current.wind_speed {
                let _ = write!(
                    details,
                    "Wind {} {}",
                    rounded(value),
                    current.wind_speed_unit
                );
            }
            screen.set_current_weather(CurrentWeather {
                condition: current.condition.as_str().into(),
                label: condition_label(&current.condition).into(),
                temperature: temperature(current.temperature, unit),
                details: details.trim_end().into(),
            });
        }
        screen.set_current_weather_available(weather.current.is_some());

        let days = weather
            .days
            .iter()
            .filter_map(|day| {
                let date = zone.to_datetime(day.timestamp).date();
                if today.is_some_and(|today| date < today) {
                    return None;
                }
                let weekday = if today == Some(date) {
                    "Today"
                } else {
                    use jiff::civil::Weekday::*;
                    match date.weekday() {
                        Monday => "Mon",
                        Tuesday => "Tue",
                        Wednesday => "Wed",
                        Thursday => "Thu",
                        Friday => "Fri",
                        Saturday => "Sat",
                        Sunday => "Sun",
                    }
                };
                let precipitation = match (day.precipitation_probability, day.precipitation) {
                    (Some(chance), _) => format!("{}%", rounded(chance)).into(),
                    (None, Some(amount)) if amount > 0.0 => {
                        let unit = if weather.precipitation_unit.is_empty() {
                            "mm"
                        } else {
                            &weather.precipitation_unit
                        };
                        let tenths = rounded(amount * 10.0);
                        format!("{}.{} {unit}", tenths / 10, tenths % 10).into()
                    }
                    _ => SharedString::default(),
                };
                let label = match day.condition.as_str() {
                    "lightning" => "Storm",
                    "lightning-rainy" => "Storm and rain",
                    "exceptional" => "Extreme",
                    condition => condition_label(condition),
                };
                Some(ForecastDay {
                    weekday: weekday.into(),
                    date: format!("{}.{}.", date.day(), date.month()).into(),
                    condition: day.condition.as_str().into(),
                    label: label.into(),
                    high: temperature(day.high, unit),
                    low: temperature(day.low, unit),
                    precipitation,
                })
            })
            .take(7)
            .collect::<Vec<_>>();
        screen.set_weather_status(if weather.current.is_none() && days.is_empty() {
            "Weather unavailable".into()
        } else {
            SharedString::default()
        });
        screen.set_forecast_days(days.as_slice().into());
    }
}

fn rounded(value: f64) -> i32 {
    (value + 0.5_f64.copysign(value)) as i32
}

fn degrees(value: f64, unit: &str) -> String {
    format!("{}{unit}", rounded(value))
}

fn temperature(value: Option<f64>, unit: &str) -> SharedString {
    value.map_or_else(|| "–".into(), |value| degrees(value, unit).into())
}

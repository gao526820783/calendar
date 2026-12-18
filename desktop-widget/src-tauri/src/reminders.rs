// 提醒模块：后端定时器驱动，每分钟检查天气，触发通知。
// PRD 7.1/7.2：下雨/下雪/降温/恶劣天气 + 预设时间天气摘要。每种每天最多推送一次。
#![allow(dead_code)]

use crate::config::{AppSettings, ReminderCycle};
use chrono::{Datelike, Timelike};
use crate::weather::{self, WeatherData};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::RwLock;

pub struct ReminderState {
    // 每类天气提醒"当天已推送"标记，key: (类型, 日期)
    sent: HashMap<String, String>,
    last_weather: Option<WeatherData>,
    // 当天已触发的预设时间提醒集合（time|日期），支持多条各自每天一次
    preset_fired: HashSet<String>,
}

impl ReminderState {
    pub fn new() -> Self {
        Self {
            sent: HashMap::new(),
            last_weather: None,
            preset_fired: HashSet::new(),
        }
    }
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn already_sent(state: &mut ReminderState, kind: &str) -> bool {
    let key = format!("{}|{}", kind, today());
    state.sent.get(kind).map(|v| v.as_str()) == Some(key.as_str())
}

fn mark_sent(state: &mut ReminderState, kind: &str) {
    state.sent.insert(kind.to_string(), format!("{}|{}", kind, today()));
}

// 返回本轮触发的「周期槽位」；None 表示当前不是触发时刻。
// daily/workday/weekly 的槽位恒为 0（每个周期最多一次）；
// every:N 的槽位是距起始时间的第几个 N 小时，用于同一天内多次触发时分别去重。
fn cycle_slot(
    cycle: &ReminderCycle,
    time: &str,
    now_hm: &str,
    minute_of_day: u32,
    weekday: u32, // 1=周一 .. 7=周日
) -> Option<u32> {
    let mut parts = time.split(':');
    let start_h: u32 = parts.next()?.parse().ok()?;
    let start_m: u32 = parts.next()?.parse().ok()?;
    let start = start_h * 60 + start_m;
    match cycle {
        ReminderCycle::Daily => (now_hm == time).then_some(0),
        ReminderCycle::Workday => (weekday <= 5 && now_hm == time).then_some(0),
        ReminderCycle::Weekly(w) => ((*w == weekday) && now_hm == time).then_some(0),
        ReminderCycle::Every(n) => {
            // 必须先判早于起始时间，否则无符号减法会溢出（如当前 08:00、起始 09:00）
            if minute_of_day < start {
                return None;
            }
            let step = (*n) * 60;
            let elapsed = minute_of_day - start;
            (elapsed % step == 0).then_some(elapsed / step)
        }
    }
}

fn is_precip_code(code: i64, snow: bool) -> bool {
    if snow {
        matches!(code, 71 | 73 | 75 | 77 | 85 | 86)
    } else {
        matches!(code, 51 | 53 | 55 | 61 | 63 | 65 | 80 | 81 | 82 | 95 | 96 | 99)
    }
}

fn future_codes(w: &WeatherData, hours: usize) -> Vec<i64> {
    w.hourly.iter().take(hours).map(|h| h.weather_code).collect()
}

// 提醒种类显式建模：去重键不再依赖通知文案，文案改动不会影响「每天一次」的去重
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReminderKind {
    Rain,
    Snow,
    Severe,
    TempDrop,
}

impl ReminderKind {
    pub fn as_key(self) -> &'static str {
        match self {
            Self::Rain => "rain",
            Self::Snow => "snow",
            Self::Severe => "severe",
            Self::TempDrop => "temp_drop",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Reminder {
    pub kind: ReminderKind,
    pub message: String,
}

pub fn evaluate(w: &WeatherData, settings: &AppSettings) -> Vec<Reminder> {
    let mut msgs = Vec::new();
    let codes2h = future_codes(w, 2);
    let r = &settings.reminders;

    if r.rain && codes2h.iter().any(|&c| is_precip_code(c, false)) {
        msgs.push(Reminder {
            kind: ReminderKind::Rain,
            message: "未来 2 小时有降水，记得带伞 ☔".into(),
        });
    }
    if r.snow && codes2h.iter().any(|&c| is_precip_code(c, true)) {
        msgs.push(Reminder {
            kind: ReminderKind::Snow,
            message: "未来 2 小时可能下雪，注意保暖 ❄️".into(),
        });
    }
    if r.severe && codes2h.iter().any(|&c| matches!(c, 95 | 96 | 99)) {
        msgs.push(Reminder {
            kind: ReminderKind::Severe,
            message: "未来 2 小时有雷暴等恶劣天气，注意安全 ⛈️".into(),
        });
    }
    // 降温：未来 6 小时温差下降超过阈值（默认 5°C）
    if r.temp_drop && w.hourly.len() >= 6 {
        let t0 = w.hourly[0].temperature;
        let t5 = w.hourly[5].temperature;
        if t0 - t5 >= 5.0 {
            msgs.push(Reminder {
                kind: ReminderKind::TempDrop,
                message: format!("未来 6 小时降温约 {:.0}°C，注意添衣 🧥", t0 - t5),
            });
        }
    }
    msgs
}

pub async fn run_loop(app: AppHandle, state: Arc<RwLock<ReminderState>>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        interval.tick().await;
        let settings = {
            let cfg = app.state::<Arc<RwLock<AppSettings>>>();
            let val = cfg.read().await.clone();
            val
        };
        let client = reqwest::Client::new();
        let w = match weather::fetch_weather(&client, &settings.city).await {
            Ok(w) => w,
            Err(_) => continue,
        };

        // 触发天气变化提醒
        let msgs = evaluate(&w, &settings);
        let mut st = state.write().await;
        st.last_weather = Some(w.clone());
        for m in msgs {
            let kind = m.kind.as_key();
            if !already_sent(&mut st, kind) {
                send_notification(&app, &settings.city, &m.message);
                mark_sent(&mut st, kind);
            }
        }
        drop(st);

        // 预设时间提醒（多条，按各自周期触发并去重）
        let now_dt = chrono::Local::now();
        let now_hm = now_dt.format("%H:%M").to_string();
        let minute_of_day = now_dt.hour() * 60 + now_dt.minute();
        let weekday = now_dt.weekday().num_days_from_monday() + 1; // 1=周一 .. 7=周日
        let day = today();
        // 收集本轮要触发的提醒（周期匹配 + 已启用），同时带上周期槽位用于去重
        let due: Vec<(crate::config::TimeReminder, u32)> = settings
            .time_reminders
            .iter()
            .filter_map(|r| {
                if !r.on {
                    return None;
                }
                let cycle = ReminderCycle::parse(&r.cycle)?;
                let slot = cycle_slot(&cycle, &r.time, &now_hm, minute_of_day, weekday)?;
                Some((r.clone(), slot))
            })
            .collect();
        let mut st = state.write().await;
        for (r, slot) in due {
            // key 含周期与槽位：不同周期可共存，每隔 N 小时的每一轮各自只推一次
            let key = format!("{}|{}|{}|{}", r.time, r.cycle, day, slot);
            if !st.preset_fired.contains(&key) {
                let body = if r.summary { preset_summary(&w) } else { preset_title(&w) };
                send_notification(&app, &settings.city, &body);
                st.preset_fired.insert(key);
            }
        }
        // 清理过期标记（非当天），key 第三段为日期
        st.preset_fired.retain(|k| k.split('|').nth(2) == Some(day.as_str()));
    }
}

fn preset_summary(w: &WeatherData) -> String {
    use crate::weather::{wind_dir_text, wind_level};
    let now = chrono::Local::now();
    let date = now.format("%-m月%-d日").to_string();
    // %u: 1=周一..7=周日 → 转成 日一二三四五六 的索引
    let week_idx = match now.format("%u").to_string().parse::<usize>().unwrap_or(7) {
        1 => 1, 2 => 2, 3 => 3, 4 => 4, 5 => 5, 6 => 6, _ => 0,
    };
    let wd = ["日", "一", "二", "三", "四", "五", "六"][week_idx];
    let desc = w_code_desc(w.current.weather_code);
    let precip = if future_codes(w, 2).iter().any(|&c| is_precip_code(c, false)) {
        "未来 2 小时有降水"
    } else {
        "未来 2 小时无降水"
    };
    format!(
        "{} 星期{}\n{} {:.0}°C，{} {} 级\n{}",
        date,
        wd,
        desc,
        w.current.temperature,
        wind_dir_text(w.current.wind_direction),
        wind_level(w.current.wind_speed),
        precip
    )
}

// 精简版提醒：只给一句温度与现象（对应设置里的「仅提醒」）
fn preset_title(w: &WeatherData) -> String {
    let desc = w_code_desc(w.current.weather_code);
    format!("{} {:.0}°C", desc, w.current.temperature)
}

fn w_code_desc(code: i64) -> &'static str {
    match code {
        0 => "晴",
        1 | 2 => "多云",
        3 => "阴",
        45 | 48 => "雾",
        51 | 53 | 55 => "毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        71 => "小雪",
        73 => "中雪",
        75 => "大雪",
        77 => "雪粒",
        80 | 81 | 82 => "阵雨",
        85 | 86 => "阵雪",
        95 | 96 | 99 => "雷暴",
        _ => "未知",
    }
}

fn send_notification(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
    // 同时向前端发事件，便于界面联动（可选）
    let _ = app.emit("weather-reminder", body);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weather_with_codes(codes: &[i64]) -> WeatherData {
        WeatherData {
            current: weather::CurrentWeather {
                temperature: 20.0,
                humidity: 50.0,
                weather_code: 0,
                wind_speed: 10.0,
                wind_direction: 90.0,
                is_day: true,
            },
            hourly: codes
                .iter()
                .map(|&c| weather::HourlyItem {
                    time: "2026-12-16T12:00".into(),
                    temperature: 20.0,
                    weather_code: c,
                    precipitation_probability: 0,
                })
                .collect(),
            daily: Vec::new(),
            updated_at: "12:00".into(),
            city: "测试".into(),
        }
    }

    // 降水提醒的 key 必须稳定为 rain，不再由文案里是否含「雨」字决定
    #[test]
    fn rain_uses_stable_key() {
        let w = weather_with_codes(&[61, 61]);
        let msgs = evaluate(&w, &AppSettings::default());
        assert!(msgs.iter().any(|m| m.kind == ReminderKind::Rain));
        assert!(msgs.iter().all(|m| m.kind.as_key() != "other"));
    }

    // 雷暴同时命中降水与恶劣天气时，两类去重键各自独立
    #[test]
    fn thunder_has_independent_severe_key() {
        let w = weather_with_codes(&[95, 95]);
        let mut settings = AppSettings::default();
        settings.reminders.severe = true;
        let msgs = evaluate(&w, &settings);
        assert!(msgs.iter().any(|m| m.kind == ReminderKind::Rain));
        assert!(msgs.iter().any(|m| m.kind == ReminderKind::Severe));
    }

    // 周期解析：每天 / 工作日 / 每周N / 每隔N小时 合法，越界与乱格式拒绝
    #[test]
    fn cycle_parse_accepts_supported_values() {
        assert_eq!(ReminderCycle::parse("daily"), Some(ReminderCycle::Daily));
        assert_eq!(ReminderCycle::parse("workday"), Some(ReminderCycle::Workday));
        assert_eq!(ReminderCycle::parse("weekly:1"), Some(ReminderCycle::Weekly(1)));
        assert_eq!(ReminderCycle::parse("weekly:7"), Some(ReminderCycle::Weekly(7)));
        assert_eq!(ReminderCycle::parse("every:2"), Some(ReminderCycle::Every(2)));
        assert_eq!(ReminderCycle::parse("weekly:8"), None);
        assert_eq!(ReminderCycle::parse("every:0"), None);
        assert_eq!(ReminderCycle::parse("every:24"), None);
        assert_eq!(ReminderCycle::parse("每月"), None);
    }

    // 工作日与每周：周末不触发工作日提醒，每周三只在周三触发
    #[test]
    fn weekday_cycles_match_only_configured_days() {
        let time = "09:00";
        // 2026-12-16 是周三；2026-12-19 是周六（此处只按传入的 weekday 参数判定）
        assert_eq!(cycle_slot(&ReminderCycle::Daily, time, "09:00", 540, 6), Some(0));
        assert_eq!(cycle_slot(&ReminderCycle::Workday, time, "09:00", 540, 3), Some(0));
        assert_eq!(cycle_slot(&ReminderCycle::Workday, time, "09:00", 540, 6), None);
        assert_eq!(cycle_slot(&ReminderCycle::Weekly(3), time, "09:00", 540, 3), Some(0));
        assert_eq!(cycle_slot(&ReminderCycle::Weekly(3), time, "09:00", 540, 4), None);
        assert_eq!(cycle_slot(&ReminderCycle::Daily, time, "09:01", 541, 3), None);
    }

    // 每隔 N 小时：从起始时间算起，整点槽位触发，非整点不触发
    #[test]
    fn interval_cycle_fires_every_n_hours() {
        let cycle = ReminderCycle::Every(2);
        assert_eq!(cycle_slot(&cycle, "09:00", "09:00", 540, 3), Some(0));
        assert_eq!(cycle_slot(&cycle, "09:00", "10:00", 600, 3), None);
        assert_eq!(cycle_slot(&cycle, "09:00", "11:00", 660, 3), Some(1));
        assert_eq!(cycle_slot(&cycle, "09:00", "13:00", 780, 3), Some(2));
        assert_eq!(cycle_slot(&cycle, "09:00", "08:00", 480, 3), None);
        assert_eq!(cycle_slot(&cycle, "09:30", "11:30", 690, 3), Some(1));
    }
}

//! 5 小时用量窗口自动激活（宿主 `tasks.v1` 定时任务）。
//!
//! 目标：5 小时额度窗口一旦可用，就发一次最小请求把新窗口“激活”并开始计时，
//! 随后记录窗口到期时间（`activeUntil`）；到期后再判断一次。
//!
//! 约束：
//! - 台账放在 `Scope::Account`，按 `activeUntil` 去重，同一窗口最多激活一次；
//! - 默认关闭（`tasks.list` 里 `enabled: false`），由宿主界面开关；
//! - 不写客户端流：激活请求直连 `/codex/responses` 并读完即丢；
//! - 任何失败都返回 `success: true` 的“未确认/稍后重试”，不把定时任务判红。

use super::{
    auth,
    client::{self, Login, Surface},
    config, models, usage,
};
use agent2api_wasm_sdk::{
    self as sdk, http, json,
    state::{self, Scope},
    Error, Result, Value,
};

pub const TASK_ID: &str = "codex-5h-activate";
const LEDGER_KEY: &str = "codex5h-activation";
const LEDGER_SCHEMA: u32 = 1;
/// 5 小时窗口长度；上游缺少 `reset_at` 时兜底。
const WINDOW_MS: i64 = 18_000_000;
/// 激活失败后的重试间隔。
const RETRY_MS: i64 = 5 * 60_000;

/// 宿主 `tasks.list`：申报定时任务，默认关闭。
///
/// Always use `interval_ms` (never `times`) so the host maintenance UI does not
/// show an editable wall-clock schedule that duplicates Halo Codex settings.
/// Cycle alignment is enforced inside `run` from `autoActivateCycleAnchor`.
pub fn tasks_list() -> Value {
    let label = if config::auto_activate_trigger() == config::ACTIVATE_TRIGGER_CYCLE {
        "5 小时窗口自动激活（周期对齐）"
    } else {
        "5 小时窗口自动激活"
    };
    json!([{
        "id": TASK_ID,
        "label": label,
        "enabled": false,
        "times": [],
        "interval_ms": config::auto_activate_interval_minutes() * 60_000,
        "utc_offset_minutes": config::ACTIVATE_UTC_OFFSET_MINUTES,
        "checkin": false
    }])
}

/// Wall-clock slots from the anchor every 5 hours, plus the point exactly
/// 5 hours *before* the anchor so the anchor itself can always open a fresh
/// window. The last +15h slot (e.g. 22:00 for a 07:00 anchor) is omitted so
/// the overnight gap absorbs the 24%5 remainder and the next day stays aligned.
/// Example: `07:00` → `02:00`, `07:00`, `12:00`, `17:00` (no `22:00` / `03:00`).
pub fn cycle_times(anchor: &str) -> Vec<String> {
    let mut minutes = cycle_minutes(anchor);
    minutes.sort_unstable();
    minutes
        .into_iter()
        .map(|total| format!("{:02}:{:02}", total / 60, total % 60))
        .collect()
}

/// Join cycle points for settings / task labels, e.g. `02:00 / 07:00 / 12:00 / 17:00`.
pub fn cycle_times_label(times: &[String]) -> String {
    times.join(" / ")
}

/// Four local minute-of-day points: `anchor−5h` and `anchor + 0/5/10h`.
fn cycle_minutes(anchor: &str) -> Vec<u32> {
    let start = config::parse_hhmm(anchor)
        .map(|(h, m)| h * 60 + m)
        .unwrap_or(7 * 60);
    let day = 24 * 60;
    let pre = (start + day - 5 * 60) % day;
    let mut minutes: Vec<u32> = (0..3).map(|step| (start + step * 5 * 60) % day).collect();
    minutes.push(pre);
    minutes
}

/// Next cycle boundary strictly after `now`, in epoch milliseconds (UTC).
pub fn next_cycle_boundary_ms(now: i64, anchor: &str, offset_minutes: i32) -> i64 {
    let mut points = cycle_minutes(anchor);
    points.sort_unstable();
    let offset_ms = i64::from(offset_minutes) * 60_000;
    let local = now.saturating_add(offset_ms);
    let day = local.div_euclid(86_400_000);
    let minute_of_day = (local.rem_euclid(86_400_000) / 60_000) as u32;
    for &point in &points {
        if point > minute_of_day {
            return day * 86_400_000 + i64::from(point) * 60_000 - offset_ms;
        }
    }
    // Past the last slot today → earliest slot tomorrow (may be a post-midnight
    // point such as 01:30 when the anchor is 10:30).
    let first = points.first().copied().unwrap_or(7 * 60);
    (day + 1) * 86_400_000 + i64::from(first) * 60_000 - offset_ms
}

/// Latest cycle boundary at or before `now`.
pub fn previous_cycle_boundary_ms(now: i64, anchor: &str, offset_minutes: i32) -> i64 {
    let mut points = cycle_minutes(anchor);
    points.sort_unstable();
    let offset_ms = i64::from(offset_minutes) * 60_000;
    let local = now.saturating_add(offset_ms);
    let day = local.div_euclid(86_400_000);
    let minute_of_day = (local.rem_euclid(86_400_000) / 60_000) as u32;
    for &point in points.iter().rev() {
        if point <= minute_of_day {
            return day * 86_400_000 + i64::from(point) * 60_000 - offset_ms;
        }
    }
    let last = points.last().copied().unwrap_or(7 * 60);
    (day - 1) * 86_400_000 + i64::from(last) * 60_000 - offset_ms
}

/// How long after a cycle point the host interval poll may still activate.
fn cycle_grace_ms() -> i64 {
    (config::auto_activate_interval_minutes() * 60_000).max(15 * 60_000)
}

/// 宿主 `tasks.categories`：维护类任务，不授予签到/领取权限。
pub fn tasks_categories() -> Value {
    json!({ TASK_ID: "maintenance" })
}

/// 读取激活台账（不存在时为空值）。
pub fn read_ledger() -> Result<Value> {
    Ok(state::get(Scope::Account, LEDGER_KEY, LEDGER_SCHEMA)?.value)
}

fn record(snapshot: &state::Snapshot, value: Value) -> Result<bool> {
    state::compare_exchange(
        Scope::Account,
        LEDGER_KEY,
        LEDGER_SCHEMA,
        snapshot.revision,
        value,
        0,
    )
}

/// 宿主 `tasks.run`：状态驱动——未激活就激活并记录到期时间，到期后再判断。
pub fn run(params: &Value) -> Result<Value> {
    if params["task"].as_str() != Some(TASK_ID) {
        return Err(Error::unsupported());
    }
    let now = sdk::now();
    let snapshot = state::get(Scope::Account, LEDGER_KEY, LEDGER_SCHEMA)?;
    let active_until = snapshot.value["activeUntil"].as_i64().unwrap_or(0);
    if active_until > now {
        return Ok(sdk::tasks::result(
            true,
            &format!("5 小时窗口激活中，到期 {}", human(active_until)),
        ));
    }

    let mut credentials = auth::credentials(false)?;
    let report = match usage::read_raw(&mut credentials) {
        Ok(report) => report,
        Err(error) => {
            return Ok(sdk::tasks::result(
                true,
                &format!("读取 Codex 用量失败：{}；下轮重试", error.message),
            ));
        }
    };
    let current = sdk::account()?;
    if current["secret"]["accessToken"] != credentials["accessToken"]
        || current["secret"]["identity"] != credentials["identity"]
    {
        return Err(Error::http(409, "查询 Codex 额度时账号凭据已更新，请重试"));
    }
    let Some(window) = usage::five_hour(&report) else {
        return Ok(sdk::tasks::result(true, "该账号没有 5 小时窗口，已跳过"));
    };
    if config::auto_activate_trigger() == config::ACTIVATE_TRIGGER_CYCLE {
        let anchor = config::auto_activate_cycle_anchor();
        let offset = config::ACTIVATE_UTC_OFFSET_MINUTES;
        let prev = previous_cycle_boundary_ms(now, &anchor, offset);
        let next = next_cycle_boundary_ms(now, &anchor, offset);
        let grace = cycle_grace_ms();
        if now < prev || now >= prev.saturating_add(grace) {
            return Ok(sdk::tasks::result(
                true,
                &format!("未到周期点（锚点 {anchor}），下次 {}", human(next)),
            ));
        }
    }
    if window.exhausted() {
        let until = window
            .resets_at
            .filter(|at| *at > now)
            .unwrap_or(now + WINDOW_MS);
        let _ = record(
            &snapshot,
            json!({ "state": "waiting", "activeUntil": until, "windowResetsAt": until, "checkedAt": now }),
        );
        return Ok(sdk::tasks::result(
            true,
            &format!("5 小时额度已用尽，等待重置：{}", human(until)),
        ));
    }

    let mut token = credentials["accessToken"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let account = credentials["accountId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if token.is_empty() || account.is_empty() {
        return Err(client::login_required());
    }
    let model = models::resolve_activate_model();
    let max_tokens = config::auto_activate_max_tokens();
    let mut attempt = activation_request(&token, &account, &model, max_tokens);
    if matches!(attempt, Err(ref error) if error.status == Some(401)) {
        credentials = auth::after_rejection(&credentials)?;
        token = credentials["accessToken"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        attempt = activation_request(&token, &account, &model, max_tokens);
    }
    let (status, confirmed) = match attempt {
        Ok(result) => result,
        Err(error) => {
            let _ = retry_later(&snapshot, now);
            return Ok(sdk::tasks::result(
                true,
                &format!(
                    "激活请求失败：{}；{} 后重试",
                    error.message,
                    human(now + RETRY_MS)
                ),
            ));
        }
    };
    if !(200..300).contains(&status) || !confirmed {
        let _ = retry_later(&snapshot, now);
        return Ok(sdk::tasks::result(
            true,
            &format!(
                "激活请求未成功（HTTP {status}）；{} 后重试",
                human(now + RETRY_MS)
            ),
        ));
    }

    let trigger = config::auto_activate_trigger();
    let until = if trigger == config::ACTIVATE_TRIGGER_CYCLE {
        next_cycle_boundary_ms(
            now,
            &config::auto_activate_cycle_anchor(),
            config::ACTIVATE_UTC_OFFSET_MINUTES,
        )
    } else {
        now + WINDOW_MS
    };
    let saved = record(
        &snapshot,
        json!({
            "state": "activated",
            "activeUntil": until,
            "activatedAt": now,
            "activatedWindowResetsAt": window.resets_at,
            "model": model.clone(),
            "trigger": trigger,
            "usedPercentBefore": window.used_percent
        }),
    )
    .unwrap_or(false);
    let mut message = if trigger == config::ACTIVATE_TRIGGER_CYCLE {
        format!(
            "已按周期点激活（锚点 {}），下次可激活 {}",
            config::auto_activate_cycle_anchor(),
            human(until)
        )
    } else {
        format!("已激活下一个 5 小时窗口，到期 {}", human(until))
    };
    if !saved {
        message.push_str("；台账已被并发更新，以最新状态为准");
    }
    Ok(sdk::tasks::result(true, &message))
}

fn retry_later(snapshot: &state::Snapshot, now: i64) -> Result<bool> {
    record(
        snapshot,
        json!({ "state": "retry", "activeUntil": now + RETRY_MS, "checkedAt": now }),
    )
}

/// 最小激活请求：直连 `/codex/responses`，读到结束或 `[DONE]` 即丢弃正文。
/// 返回 `(HTTP 状态, 是否确认窗口已开始)`。
fn activation_request(
    token: &str,
    account: &str,
    model: &str,
    max_tokens: i64,
) -> Result<(u16, bool)> {
    let login = Login { token, account };
    let mut headers = client::headers(login, Surface::Chat)?;
    headers["Accept"] = json!("text/event-stream");
    let mut body = json!({
        "model": model,
        "instructions": "",
        "input": [{"type":"message","role":"user","content":[{"type":"input_text","text":"ok"}]}],
        "stream": true,
        "store": false,
        "parallel_tool_calls": false
    });
    if max_tokens > 0 {
        body["max_output_tokens"] = json!(max_tokens);
    }
    let mut response = http::open("POST", client::RESPONSES_URL, headers, Some(&body))?;
    let status = response.status;
    if !(200..300).contains(&status) {
        return Ok((status, false));
    }
    let mut buffer = Vec::new();
    while let Some(chunk) = response.read()? {
        if buffer.len().saturating_add(chunk.len()) > 256 * 1024 {
            break;
        }
        buffer.extend_from_slice(&chunk);
        if buffer.windows(6).any(|window| window == b"[DONE]") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let failed = text.contains("\"type\":\"error\"")
        || text.contains("\"type\": \"error\"")
        || text.contains("response.failed");
    Ok((status, !failed))
}

/// 把毫秒时间戳写成 `YYYY-MM-DD HH:MM UTC`，仅供任务消息展示。
fn human(at: i64) -> String {
    if at <= 0 {
        return "未知".into();
    }
    let seconds = at.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3600,
        (rest % 3600) / 60
    )
}

/// Howard Hinnant 的 civil-from-days，避免为一个展示字符串引入格式化特性。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_times_include_pre_anchor_skip_late_slot() {
        assert_eq!(
            cycle_times("07:00"),
            vec![
                "02:00".to_string(),
                "07:00".to_string(),
                "12:00".to_string(),
                "17:00".to_string()
            ]
        );
        // No +15h (20:30); 05:30 is the pre-anchor that protects 10:30.
        assert_eq!(
            cycle_times("10:30"),
            vec![
                "05:30".to_string(),
                "10:30".to_string(),
                "15:30".to_string(),
                "20:30".to_string()
            ]
        );
    }

    #[test]
    fn next_cycle_boundary_aligns_to_wall_clock() {
        let offset = 480;
        let day = 20_000_i64;
        let offset_ms = i64::from(offset) * 60_000;
        let at_0705 = day * 86_400_000 + (7 * 60 + 5) * 60_000 - offset_ms;
        assert_eq!(
            next_cycle_boundary_ms(at_0705, "07:00", offset),
            day * 86_400_000 + (12 * 60) * 60_000 - offset_ms
        );
        // After 17:00 → next day's 02:00 (overnight gap absorbs the remainder).
        let at_1705 = day * 86_400_000 + (17 * 60 + 5) * 60_000 - offset_ms;
        assert_eq!(
            next_cycle_boundary_ms(at_1705, "07:00", offset),
            (day + 1) * 86_400_000 + (2 * 60) * 60_000 - offset_ms
        );
        // 02:00 activation expires at 07:00 so the anchor can reset.
        let at_0205 = day * 86_400_000 + (2 * 60 + 5) * 60_000 - offset_ms;
        assert_eq!(
            next_cycle_boundary_ms(at_0205, "07:00", offset),
            day * 86_400_000 + (7 * 60) * 60_000 - offset_ms
        );
        // 22:00 is not a slot; next is still 02:00.
        let at_2205 = day * 86_400_000 + (22 * 60 + 5) * 60_000 - offset_ms;
        assert_eq!(
            next_cycle_boundary_ms(at_2205, "07:00", offset),
            (day + 1) * 86_400_000 + (2 * 60) * 60_000 - offset_ms
        );
        assert_eq!(
            previous_cycle_boundary_ms(at_0705, "07:00", offset),
            day * 86_400_000 + (7 * 60) * 60_000 - offset_ms
        );
        assert_eq!(
            previous_cycle_boundary_ms(at_0205, "07:00", offset),
            day * 86_400_000 + (2 * 60) * 60_000 - offset_ms
        );
    }
}

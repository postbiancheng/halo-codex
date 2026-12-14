use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

pub const TRANSPORT_WS: &str = "websocket";
pub const TRANSPORT_HTTP: &str = "http-sse";
/// Mainstream Codex CLI semver (`originator/version` and `?client_version=`). Prefer a
/// version that matches `~/.codex/models_cache.json` / current `@openai/codex`. Bumped at
/// release time to track the current mainstream CLI; users can still override in settings.
pub const DEFAULT_CLIENT_VERSION: &str = "0.177.4";
/// Catalog / usage identity; chat WebSocket historically used `pi` and stays that way unless overridden.
pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";
pub const DEFAULT_CHAT_ORIGINATOR: &str = "pi";
pub const REASONING_AUTO: &str = "auto";

/// Settings form section for 5h auto-activate (host has no nested field groups;
/// contiguous keys + shared label prefix keep them one visual block).
pub(crate) const ACTIVATE_GROUP_PREFIX: &str = "5 小时激活 · ";

pub fn schema() -> Value {
    json!({
        "version": 1,
        "title": "Halo Codex",
        "description": "",
        "runtime_overrides": false,
        "fields": [
            {
                "key": "transport",
                "label": "转发方式",
                "type": "select",
                "default": TRANSPORT_WS,
                "description": "WebSocket：长连接（默认）。HTTP SSE：POST /codex/responses。",
                "options": [
                    { "value": TRANSPORT_WS, "label": "WebSocket" },
                    { "value": TRANSPORT_HTTP, "label": "HTTP SSE" }
                ]
            },
            {
                "key": "maxStreamContinues",
                "type": "number",
                "label": "断流续写次数",
                "minimum": 0, "maximum": MAX_CONTINUES, "default": MAX_CONTINUES,
                "description": "纯文本断流后最多续写几次。0 关闭；可能多耗额度或重复输出。"
            },
            {
                "key": "clientVersion",
                "label": "客户端版本",
                "type": "string",
                "default": DEFAULT_CLIENT_VERSION,
                "trim": true,
                "empty_is_default": true,
                "max_length": 32,
                "pattern": "^[0-9]+(\\.[0-9]+){1,3}([.-][0-9A-Za-z]+)*$",
                "description": "请求中的 client_version。建议与本机 Codex CLI 一致；留空用插件默认。"
            },
            {
                "key": "originator",
                "label": "Originator",
                "type": "string",
                "default": DEFAULT_ORIGINATOR,
                "trim": true,
                "empty_is_default": true,
                "max_length": 64,
                "description": "目录与用量默认 codex_cli_rs；对话默认 pi。留空用插件默认。"
            },
            {
                "key": "reasoningEffort",
                "label": "默认推理强度",
                "type": "select",
                "default": REASONING_AUTO,
                "description": "请求未带 reasoning / reasoning_effort 时使用。「跟随请求」不覆盖。",
                "options": [
                    { "value": REASONING_AUTO, "label": "跟随请求" },
                    { "value": "minimal", "label": "minimal" },
                    { "value": "low", "label": "low" },
                    { "value": "medium", "label": "medium" },
                    { "value": "high", "label": "high" },
                    { "value": "xhigh", "label": "xhigh" },
                    { "value": "max", "label": "max" }
                ]
            },
            {
                "key": "autoActivateModel",
                "label": format!("{}模型", ACTIVATE_GROUP_PREFIX),
                "type": "select",
                "default": ACTIVATE_MODEL_AUTO,
                "description": "激活探测所用模型。「自动」按 luna → terra → sol → astra 选取较低消耗型号。",
                "options": [
                    { "value": ACTIVATE_MODEL_AUTO, "label": "自动（低消耗优先）" }
                ]
            },
            {
                "key": "autoActivateTrigger",
                "label": format!("{}触发策略", ACTIVATE_GROUP_PREFIX),
                "type": "select",
                "default": ACTIVATE_TRIGGER_INTERVAL,
                "description": "窗口可用：按检查间隔轮询。周期对齐：按「周期锚点」推算本地时刻触发。",
                "options": [
                    { "value": ACTIVATE_TRIGGER_INTERVAL, "label": "窗口可用" },
                    { "value": ACTIVATE_TRIGGER_CYCLE, "label": "周期对齐" }
                ]
            },
            {
                "key": "autoActivateCycleAnchor",
                "label": format!("{}周期锚点", ACTIVATE_GROUP_PREFIX),
                "type": "select",
                "default": DEFAULT_ACTIVATE_CYCLE_ANCHOR,
                "description": "配合「触发策略 → 周期对齐」。UTC+8，半小时一档。每日四档：锚点−5h / 锚点 / +5h / +10h（不含 +15h）。选「窗口可用」时忽略此项。",
                "options": cycle_anchor_options()
            },
            {
                "key": "autoActivateIntervalMinutes",
                "type": "number",
                "label": format!("{}检查间隔", ACTIVATE_GROUP_PREFIX),
                "minimum": 5, "maximum": 120, "default": 10,
                "description": "宿主检查间隔（分钟）。窗口可用时用于空闲探测；周期对齐时用于锚点后的轮询。检查不消耗额度。"
            }
        ]
    })
}

const MAX_CONTINUES: u8 = 5;
/// Settings value: pick the cheapest chat model from the live catalog.
pub const ACTIVATE_MODEL_AUTO: &str = "auto";
/// Concrete fallback when the catalog is empty or auto-ranking finds nothing.
pub const DEFAULT_ACTIVATE_MODEL: &str = "gpt-6-luna";
pub const ACTIVATE_TRIGGER_INTERVAL: &str = "interval";
pub const ACTIVATE_TRIGGER_CYCLE: &str = "cycle";
pub const DEFAULT_ACTIVATE_CYCLE_ANCHOR: &str = "07:00";
/// Local timezone for cycle wall-clock times (China UTC+8).
pub const ACTIVATE_UTC_OFFSET_MINUTES: i32 = 480;
const DEFAULT_ACTIVATE_TOKENS: i64 = 16;
const DEFAULT_ACTIVATE_INTERVAL_MINUTES: i64 = 10;

/// Half-hour wall-clock choices for the cycle anchor (host has no time picker).
fn cycle_anchor_options() -> Vec<Value> {
    let mut options = Vec::with_capacity(48);
    for hour in 0..24u32 {
        for minute in [0u32, 30] {
            let value = format!("{hour:02}:{minute:02}");
            options.push(json!({ "value": value, "label": value }));
        }
    }
    options
}

pub fn max_stream_continues() -> u8 {
    let Ok(value) = sdk::settings::get("maxStreamContinues") else {
        return 0;
    };
    if value.is_null() {
        return MAX_CONTINUES;
    }
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(MAX_CONTINUES)).contains(n))
        .unwrap_or(0.0) as u8
}

pub fn auto_activate_max_tokens() -> i64 {
    DEFAULT_ACTIVATE_TOKENS
}

pub fn auto_activate_interval_minutes() -> i64 {
    let value = sdk::settings::get("autoActivateIntervalMinutes").unwrap_or(Value::Null);
    let value = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(DEFAULT_ACTIVATE_INTERVAL_MINUTES);
    value.clamp(5, 120)
}

pub fn auto_activate_trigger() -> &'static str {
    let value = sdk::settings::get("autoActivateTrigger").unwrap_or(Value::Null);
    match value.as_str().map(str::trim).unwrap_or("") {
        ACTIVATE_TRIGGER_CYCLE => ACTIVATE_TRIGGER_CYCLE,
        _ => ACTIVATE_TRIGGER_INTERVAL,
    }
}

pub fn auto_activate_cycle_anchor() -> String {
    let value = sdk::settings::get("autoActivateCycleAnchor").unwrap_or(Value::Null);
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    if parse_hhmm(trimmed).is_some() {
        normalize_hhmm(trimmed)
    } else {
        DEFAULT_ACTIVATE_CYCLE_ANCHOR.to_string()
    }
}

pub fn parse_hhmm(text: &str) -> Option<(u32, u32)> {
    let (h, m) = text.split_once(':')?;
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour <= 23 && minute <= 59 {
        Some((hour, minute))
    } else {
        None
    }
}

fn normalize_hhmm(text: &str) -> String {
    let (hour, minute) = parse_hhmm(text).unwrap_or((7, 0));
    format!("{hour:02}:{minute:02}")
}

pub fn transport() -> Result<String> {
    let value = sdk::settings::get("transport")?;
    Ok(match value.as_str().map(str::trim).unwrap_or("") {
        TRANSPORT_HTTP => TRANSPORT_HTTP.into(),
        _ => TRANSPORT_WS.into(),
    })
}

pub fn client_version() -> Result<String> {
    Ok(sanitize_version(
        sdk::settings::get("clientVersion")?
            .as_str()
            .map(str::trim)
            .unwrap_or(""),
    ))
}

pub fn originator(for_chat: bool) -> Result<String> {
    let value = sdk::settings::get("originator")?;
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(if for_chat {
            DEFAULT_CHAT_ORIGINATOR.into()
        } else {
            DEFAULT_ORIGINATOR.into()
        });
    }
    Ok(sanitize_token(
        trimmed,
        if for_chat {
            DEFAULT_CHAT_ORIGINATOR
        } else {
            DEFAULT_ORIGINATOR
        },
    ))
}

pub fn user_agent(for_chat: bool) -> Result<String> {
    let originator = originator(for_chat)?;
    let version = client_version()?;
    Ok(format!(
        "{originator}/{version} Halo-Codex/{}",
        env!("CARGO_PKG_VERSION")
    ))
}

pub fn reasoning_effort() -> Result<Option<String>> {
    let value = sdk::settings::get("reasoningEffort")?;
    Ok(match value.as_str().map(str::trim).unwrap_or("") {
        "" | REASONING_AUTO => None,
        effort
            if matches!(
                effort,
                "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) =>
        {
            Some(effort.into())
        }
        _ => None,
    })
}

fn sanitize_version(trimmed: &str) -> String {
    if trimmed.is_empty()
        || trimmed.len() > 32
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || !trimmed.as_bytes()[0].is_ascii_digit()
    {
        DEFAULT_CLIENT_VERSION.into()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_token(trimmed: &str, fallback: &str) -> String {
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        fallback.into()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_version_and_originator_boundaries() {
        assert_eq!(sanitize_version("1.2.3-beta_1"), "1.2.3-beta_1");
        assert_eq!(sanitize_version(&"1".repeat(32)), "1".repeat(32));
        for invalid in ["", "version", "1.2\r\nX-Test: injected", "版本", "1/2"] {
            assert_eq!(sanitize_version(invalid), DEFAULT_CLIENT_VERSION);
        }
        assert_eq!(sanitize_version(&"1".repeat(33)), DEFAULT_CLIENT_VERSION);

        assert_eq!(
            sanitize_token("codex_cli-rs.1_test", "fallback"),
            "codex_cli-rs.1_test"
        );
        assert_eq!(sanitize_token(&"a".repeat(64), "fallback"), "a".repeat(64));
        for invalid in ["", "bad token", "bad\r\nheader", "客户端"] {
            assert_eq!(sanitize_token(invalid, "fallback"), "fallback");
        }
        assert_eq!(sanitize_token(&"a".repeat(65), "fallback"), "fallback");
    }
}

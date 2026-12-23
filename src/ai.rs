use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CLAUDE_USAGE: &str = "https://api.anthropic.com/api/oauth/usage";
const REUSE: Duration = Duration::from_secs(300);
const FORCED_REUSE: Duration = Duration::from_secs(30);
const CODEX_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub plan: String,
    pub limits: Vec<Limit>,
    pub status: String,
    pub stale: bool,
    pub fetched_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Limit {
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
}

static CACHE: Mutex<Option<HashMap<String, (Instant, Provider)>>> = Mutex::new(None);

pub fn usage(refresh: bool) -> Vec<Provider> {
    let mut providers = Vec::new();
    if let Some(dir) = claude_dir().filter(|dir| dir.join(".credentials.json").is_file()) {
        providers.push(cached("claude", refresh, || claude(&dir)));
    }
    if let Some(codex) = codex_binary() {
        providers.push(cached("codex", refresh, || codex_usage(&codex)));
    }
    providers
}

fn cached(id: &str, refresh: bool, fetch: impl FnOnce() -> Provider) -> Provider {
    let reuse = if refresh { FORCED_REUSE } else { REUSE };
    {
        let cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, provider)) = cache.as_ref().and_then(|c| c.get(id)) {
            if at.elapsed() < reuse {
                return provider.clone();
            }
        }
    }
    let mut fresh = fetch();
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let map = cache.get_or_insert_with(HashMap::new);
    if fresh.limits.is_empty() {
        if let Some((_, previous)) = map.get(id) {
            if !previous.limits.is_empty() {
                fresh.limits = previous.limits.clone();
                fresh.fetched_at = previous.fetched_at;
                fresh.stale = true;
                if fresh.plan.is_empty() {
                    fresh.plan = previous.plan.clone();
                }
            }
        }
    }
    map.insert(id.to_string(), (Instant::now(), fresh.clone()));
    fresh
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn claude_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => dirs::home_dir().map(|home| home.join(".claude")),
    }
}

fn claude(dir: &std::path::Path) -> Provider {
    let mut provider = Provider {
        id: "claude".into(),
        name: "Claude".into(),
        ..Provider::default()
    };
    let login = std::fs::read_to_string(dir.join(".credentials.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("claudeAiOauth").cloned());
    let Some(login) = login else {
        provider.status = "not signed in; run `claude auth login`".into();
        return provider;
    };
    provider.plan = claude_plan(
        login
            .get("subscriptionType")
            .and_then(Value::as_str)
            .unwrap_or(""),
        login
            .get("rateLimitTier")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let token = login
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires_ms = login.get("expiresAt").and_then(Value::as_u64).unwrap_or(0);
    if token.is_empty() {
        provider.status = "not signed in; run `claude auth login`".into();
        return provider;
    }
    if expires_ms > 0 && expires_ms / 1000 < now() {
        provider.status = "sign-in expired; start Claude Code to refresh it".into();
        return provider;
    }
    let headers = format!(
        "Authorization: Bearer {token}\nanthropic-beta: oauth-2025-04-20\nAccept: application/json\n"
    );
    match fetch(CLAUDE_USAGE, &headers) {
        Ok((200, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(payload) => {
                provider.limits = claude_limits(&payload);
                provider.fetched_at = Some(now());
                if provider.limits.is_empty() {
                    provider.status = "Anthropic returned no limits".into();
                }
            }
            Err(_) => provider.status = "Anthropic returned an unreadable answer".into(),
        },
        Ok((429, _)) => provider.status = "Anthropic is limiting checks; try again shortly".into(),
        Ok((401 | 403, _)) => {
            provider.status =
                "Anthropic refused the sign-in; start Claude Code to refresh it".into()
        }
        Ok((code, _)) => provider.status = format!("Anthropic answered {code}"),
        Err(err) => provider.status = err,
    }
    provider
}

fn fetch(url: &str, headers: &str) -> Result<(u16, String), String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-H",
            "@-",
            "-w",
            "\n%{http_code}",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "curl is not installed".to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(headers.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|err| format!("curl failed: {err}"))?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_str()));
    match code.trim().parse::<u16>() {
        Ok(0) | Err(_) => Err("could not reach the usage endpoint".into()),
        Ok(code) => Ok((code, body.to_string())),
    }
}

fn claude_plan(subscription: &str, tier: &str) -> String {
    let mut plan = capitalize(subscription);
    if let Some(start) = tier.to_lowercase().find("max_") {
        let multiplier: String = tier[start + 4..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if !multiplier.is_empty() {
            if plan.is_empty() {
                plan = "Max".into();
            }
            plan = format!("{plan} {multiplier}");
        }
    }
    plan
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn percent(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let n = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().trim_end_matches('%').parse().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

fn claude_limits(payload: &Value) -> Vec<Limit> {
    let mut limits = Vec::new();
    for (key, label) in [("five_hour", "session"), ("seven_day", "week")] {
        let Some(bucket) = payload.get(key).filter(|b| b.is_object()) else {
            continue;
        };
        if let Some(used) = percent(bucket.get("utilization")) {
            limits.push(Limit {
                label: label.into(),
                percent: used,
                resets_at: bucket
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(iso_to_unix),
            });
        }
    }
    for entry in payload
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(model) = entry.pointer("/scope/model") else {
            continue;
        };
        let name = model
            .get("display_name")
            .or_else(|| model.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let Some(used) = percent(entry.get("percent")).filter(|_| !name.is_empty()) else {
            continue;
        };
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let window = if kind.contains("week") || kind.contains("day") {
            " week"
        } else if kind.contains("hour") || kind.contains("session") {
            " session"
        } else {
            ""
        };
        let label = format!("{}{window}", name.to_lowercase());
        if limits.iter().any(|l| l.label == label) {
            continue;
        }
        limits.push(Limit {
            label,
            percent: used,
            resets_at: entry
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(iso_to_unix),
        });
    }
    limits
}

fn iso_to_unix(text: &str) -> Option<i64> {
    let text = text.trim();
    let date = text.get(0..10)?;
    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let time = text.get(11..19)?;
    let mut clock = time.split(':').map(|p| p.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    let rest = text.get(19..).unwrap_or("");
    let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest {
        "" | "Z" | "z" => 0,
        zone => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let digits: String = zone[1..].chars().filter(char::is_ascii_digit).collect();
            let hours: i64 = digits.get(0..2)?.parse().ok()?;
            let minutes: i64 = digits.get(2..4).unwrap_or("0").parse().ok()?;
            sign * (hours * 3600 + minutes * 60)
        }
    };
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn codex_binary() -> Option<PathBuf> {
    which::which("codex").ok()
}

fn codex_usage(binary: &std::path::Path) -> Provider {
    let mut provider = Provider {
        id: "codex".into(),
        name: "Codex".into(),
        ..Provider::default()
    };
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")));
    let signed_in = std::env::var_os("CODEX_ACCESS_TOKEN").is_some()
        || home.as_ref().is_some_and(|h| h.join("auth.json").is_file());
    if !signed_in {
        provider.status = "not signed in; run `codex login`".into();
        return provider;
    }
    match codex_rate_limits(binary) {
        Ok(result) => {
            let (plan, limits) = codex_limits(&result);
            provider.plan = plan;
            provider.limits = limits;
            provider.fetched_at = Some(now());
            if provider.limits.is_empty() {
                provider.status = "Codex reported no limits".into();
            }
        }
        Err(err) => provider.status = err,
    }
    provider
}

fn codex_rate_limits(binary: &std::path::Path) -> Result<Value, String> {
    let mut child = Command::new(binary)
        .args(["-s", "read-only", "-a", "on-request", "app-server"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("could not start codex: {err}"))?;
    let stdout = child.stdout.take().ok_or("codex gave no output")?;
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str::<Value>(&line) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        }
    });
    let result = (|| {
        let mut stdin = child.stdin.take().ok_or("codex took no input")?;
        let mut send = |message: Value| {
            writeln!(stdin, "{message}")
                .and_then(|_| stdin.flush())
                .map_err(|_| "codex exited early".to_string())
        };
        let deadline = Instant::now() + CODEX_TIMEOUT;
        let wait_for = |id: i64| -> Result<Value, String> {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let message = rx
                    .recv_timeout(left)
                    .map_err(|_| "codex did not answer in time".to_string())?;
                if message.get("id").and_then(Value::as_i64) == Some(id) {
                    return Ok(message);
                }
            }
        };
        send(json!({
            "id": 1,
            "method": "initialize",
            "params": { "clientInfo": { "name": "epochoxide", "version": env!("CARGO_PKG_VERSION") } }
        }))?;
        wait_for(1)?;
        send(json!({ "method": "initialized", "params": {} }))?;
        send(json!({ "id": 2, "method": "account/rateLimits/read", "params": {} }))?;
        let reply = wait_for(2)?;
        if let Some(error) = reply.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(if message.to_lowercase().contains("auth") {
                "not signed in; run `codex login`".to_string()
            } else {
                format!("codex: {message}")
            });
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn codex_limits(result: &Value) -> (String, Vec<Limit>) {
    let mut buckets: Vec<(String, &Value)> =
        match result.get("rateLimitsByLimitId").and_then(Value::as_object) {
            Some(map) if !map.is_empty() => map
                .iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, v)| (k.clone(), v))
                .collect(),
            _ => result
                .get("rateLimits")
                .filter(|v| v.is_object())
                .map(|v| vec![("codex".to_string(), v)])
                .unwrap_or_default(),
        };
    buckets.sort_by_key(|(id, _)| id != "codex");
    let single = buckets.len() == 1;
    let plan = buckets
        .iter()
        .find_map(|(_, b)| b.get("planType").and_then(Value::as_str))
        .map(capitalize)
        .unwrap_or_default();
    let mut limits = Vec::new();
    for (id, bucket) in &buckets {
        let general = id == "codex" || (single && bucket.get("limitName").is_none());
        let name = bucket
            .get("limitName")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_lowercase();
        for window in [bucket.get("primary"), bucket.get("secondary")]
            .into_iter()
            .flatten()
        {
            let Some(used) = percent(window.get("usedPercent")) else {
                continue;
            };
            let minutes = window
                .get("windowDurationMins")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let span = match minutes {
                m if m >= 6 * 24 * 60 => "week".to_string(),
                m if m >= 24 * 60 => format!("{}-day", m / (24 * 60)),
                m if m >= 60 => "session".to_string(),
                m if m > 0 => format!("{m}m"),
                _ => String::new(),
            };
            let label = match (general, span.is_empty()) {
                (true, false) => span,
                (true, true) => "limit".into(),
                (false, false) => format!("{name} {span}"),
                (false, true) => name.clone(),
            };
            limits.push(Limit {
                label,
                percent: used,
                resets_at: window
                    .get("resetsAt")
                    .and_then(Value::as_i64)
                    .filter(|t| *t > 0),
            });
        }
    }
    (plan, limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_read_like_the_subscription() {
        assert_eq!(claude_plan("pro", "default_claude_ai"), "Pro");
        assert_eq!(claude_plan("max", "default_claude_max_20x"), "Max 20x");
        assert_eq!(claude_plan("team", "default_claude_max_5x"), "Team 5x");
    }

    #[test]
    fn iso_times_become_unix_seconds() {
        assert_eq!(iso_to_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            iso_to_unix("2026-12-23T18:00:00.123456+00:00"),
            Some(1_798_048_800)
        );
        assert_eq!(
            iso_to_unix("2026-12-23T13:00:00-05:00"),
            Some(1_798_048_800)
        );
    }

    #[test]
    fn claude_limits_read_the_flat_and_scoped_windows() {
        let payload = json!({
            "five_hour": { "utilization": 42.0, "resets_at": "2026-12-23T18:00:00+00:00" },
            "seven_day": { "utilization": "17%", "resets_at": null },
            "seven_day_opus": null,
            "limits": [
                { "scope": { "model": { "display_name": "Opus" } }, "kind": "weekly_scoped", "percent": 8 }
            ]
        });
        let limits = claude_limits(&payload);
        assert_eq!(limits.len(), 3);
        assert_eq!(limits[0].label, "session");
        assert_eq!(limits[0].resets_at, Some(1_798_048_800));
        assert_eq!(limits[1].percent, 17.0);
        assert_eq!(limits[2].label, "opus week");
    }

    #[test]
    fn codex_limits_name_their_windows() {
        let result = json!({
            "rateLimits": {
                "planType": "plus",
                "primary": { "usedPercent": 30, "windowDurationMins": 300, "resetsAt": 1_798_048_800 },
                "secondary": { "usedPercent": 12, "windowDurationMins": 10080 }
            }
        });
        let (plan, limits) = codex_limits(&result);
        assert_eq!(plan, "Plus");
        assert_eq!(limits[0].label, "session");
        assert_eq!(limits[0].resets_at, Some(1_798_048_800));
        assert_eq!(limits[1].label, "week");
    }
}

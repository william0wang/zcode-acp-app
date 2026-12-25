//! account/usage_stats (Proposal 0002) — the combined multi-provider quota
//! behind `/api/quota` and the ACP `account/usage_stats` result, ported from
//! `src/lib/types.ts`.
//!
//! Server reference: `src/handlers/account.ts` (`UsageStatsResult`) plus
//! `src/quota/types.ts` (`QuotaItem`), `src/quota/opencode-go`,
//! `src/quota/ollama-cloud`, `src/quota/antigravity` for the section shapes.
//! GLM items pass through verbatim (counts, reset timestamps, per-model
//! details); Go windows carry the countdown resolved to absolute epoch ms.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One rendered line of the GLM section (server `QuotaItem`, quota/types.ts).
///
/// Divergence note (server wins): the server ALWAYS carries `leftPercent`
/// (= 100 - usedPercent) on every item; the TS type omits it. Kept optional
/// here so older-hub payloads still decode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaItem {
    /// Stable key derived from type+number, e.g. "token_5h" / "mcp".
    pub key: String,
    /// Human-readable label for the line, e.g. "5h" / "MCP" / "Week".
    pub label: String,
    /// Used percentage, clamped to [0, 100].
    pub used_percent: f64,
    /// Remaining percentage = 100 - usedPercent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_reset_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Vec<QuotaModelDetail>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaModelDetail {
    pub model_code: String,
    pub usage: u64,
}

/// GLM section — `items` present only on success
/// (kind: success | auth_error | rate_limited | unavailable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlmUsageStats {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<QuotaItem>>,
}

/// Opencode Go window keys (server `GoWindowKey`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoWindowKey {
    Rolling,
    Weekly,
    Monthly,
}

/// One Opencode Go window with the reset countdown resolved to epoch ms.
/// Labels follow the CLI card: rolling → "5h", weekly → "Week",
/// monthly → "Month".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoWindowEntry {
    pub key: GoWindowKey,
    pub label: String,
    pub usage_percent: f64,
    pub resets_at: u64,
}

/// Opencode Go section — `windows` present only on success
/// (kind: success | not_configured | auth_error | unavailable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoUsageStats {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<GoWindowEntry>>,
}

/// Ollama Cloud window keys (server `OcWindowEntry["key"]`: the closed set
/// "session" | "weekly" | "monthly").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OcWindowKey {
    Session,
    Weekly,
    Monthly,
}

/// One Ollama Cloud window (bridge 0.41.0): whichever windows the account's
/// plan exposes (legacy: 5h + Week; credit plans: Month). ollama.com returns
/// fractions only — reset moments are derived hub-side (bridge 0.42.0) and
/// ride along when available.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcWindowEntry {
    pub key: OcWindowKey,
    pub label: String,
    pub usage_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// Ollama Cloud spend detail (analytics API, 2026-10+): usage in USD over the
/// rolling 30d window.
///
/// Divergence note (server wins): the whole block is absent from the TS
/// type; the server attaches it whenever the analytics API reports a spend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcUsageDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub usage_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// The rolling window the spend covers — always "30d".
    pub window: String,
}

/// Ollama Cloud section — `windows` present only on success
/// (kind: success | not_configured | auth_error | unavailable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OllamaUsageStats {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<OcWindowEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<OcUsageDetail>,
}

/// One limit window of an Antigravity model group (bridge 0.105, server
/// `quota/antigravity.ts`). The hub runs the engine CLI's own `/usage`
/// headless — no ACP surface exists for these limits — and turns the
/// reported remaining fraction into a used percentage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityBucket {
    /// The upstream's bucket id, e.g. "gemini-weekly".
    pub id: String,
    /// The upstream's window word, e.g. "weekly".
    pub window: String,
    /// A short row label by window ("Week"); the upstream's name for a
    /// window it has not shown before.
    pub label: String,
    /// Used percentage (0–100) — the upstream reports what REMAINS.
    pub usage_percent: f64,
    /// Epoch ms when the window refills, when the upstream names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// One model group: its models share the group's buckets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityGroup {
    pub name: String,
    /// The upstream's sentence naming the models in the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub buckets: Vec<AntigravityBucket>,
}

/// Antigravity section — `groups` present only on success (kind: success |
/// not_configured | unavailable). `not_configured` is the engine's CLI
/// missing on the hub's machine: omit the section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityUsageStats {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<AntigravityGroup>>,
}

/// `/api/quota` and `account/usage_stats` result (server `UsageStatsResult`,
/// handlers/account.ts).
///
/// Divergence note (server wins): the server now ALWAYS sends `ollama`; the
/// TS type carries `ollama?` (bridge <0.41 tolerance). Stays optional for
/// cross-version payload tolerance, exactly like the TS `ollama?`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsageStats {
    pub glm: GlmUsageStats,
    pub opencode: GoUsageStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama: Option<OllamaUsageStats>,
    /// Antigravity (bridge 0.105): optional like `ollama` — an older hub
    /// sends no such section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<AntigravityUsageStats>,
}

/// `quota/status` (ACP 2.16.0): the standard quota snapshot's pools. One
/// [`QuotaPool`] per provider/account allowance, in display order; replaced
/// whole by every answer. A provider with no pool is not configured.
///
/// Parse a result the permissive way TS `parseQuotaPools` reads it: a pool or
/// meter missing its id is skipped, a value of the wrong JSON type is
/// omitted, and an answer without a `pools` array reads as no pools. The
/// pools ARE the snapshot — nothing else on the answer is read
/// (`_meta.zcode.usageStats` is the private form of values the standard
/// carries).
pub fn parse_quota_status(raw: &Value) -> Vec<QuotaPool> {
    let Some(items) = raw.get("pools").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            let pool_id = o.get("poolId")?.as_str()?.to_string();
            Some(QuotaPool {
                pool_id,
                label: o.get("label").and_then(Value::as_str).map(str::to_string),
                description: o
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                state: o.get("state").and_then(Value::as_str).map(str::to_string),
                meters: o.get("meters").map(parse_quota_meters).unwrap_or_default(),
            })
        })
        .collect()
}

fn parse_quota_meters(raw: &Value) -> Vec<QuotaMeter> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            let meter_id = o.get("meterId")?.as_str()?.to_string();
            Some(QuotaMeter {
                meter_id,
                label: o.get("label").and_then(Value::as_str).map(str::to_string),
                used_percent: o.get("usedPercent").and_then(Value::as_f64),
                used: o.get("used").and_then(Value::as_f64),
                limit: o.get("limit").and_then(Value::as_f64),
                remaining: o.get("remaining").and_then(Value::as_f64),
                unit: o.get("unit").and_then(Value::as_str).map(str::to_string),
                window: o.get("window").and_then(Value::as_str).map(str::to_string),
                resets_at: o.get("resetsAt").and_then(Value::as_str).map(str::to_string),
                status: o.get("status").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect()
}

/// One provider's allowance pool (standard `QuotaPool`). `pool_id` is opaque
/// and stable across snapshots; known ids today: `glm`, `opencode`, `ollama`,
/// `zcode` (Start Plan), `antigravity:<group>`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPool {
    pub pool_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `available` | `exhausted` | `unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default)]
    pub meters: Vec<QuotaMeter>,
}

/// One measurement of a quota pool (standard `QuotaMeter`). Every value is
/// optional; show only what the bridge reported. `used_percent` may exceed
/// 100, `window` is an ISO 8601 duration and `resets_at` an RFC 3339 stamp.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaMeter {
    pub meter_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// `ok` | `warning` | `exceeded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl QuotaMeter {
    /// The meter's reset instant as epoch ms (`resetsAt` parsed as RFC 3339).
    pub fn resets_at_ms(&self) -> Option<u64> {
        self.resets_at.as_deref().and_then(parse_rfc3339_ms)
    }
}

/// Parse an RFC 3339 timestamp (`2026-12-24T10:00:00.000Z`,
/// `2026-12-24T18:00:00+08:00`) to epoch ms. `None` on anything malformed
/// (the TS `Date.parse(resetsAt) || undefined` shape).
pub fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (date, rest) = s.split_once(['T', 't'])?;
    let (time, offset_secs) = if let Some(tail) = rest.strip_suffix(['Z', 'z']) {
        (tail, 0i64)
    } else {
        let split = rest.rfind(['+', '-'])?;
        let (time, offset) = rest.split_at(split);
        (time, parse_offset_secs(offset)?)
    };
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some()
        || year < 0
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
    {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let seconds_part = time_parts.next()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }
    let (sec_text, fraction) = match seconds_part.split_once('.') {
        Some((secs, frac)) => (secs, Some(frac)),
        None => (seconds_part, None),
    };
    let second: u32 = sec_text.parse().ok()?;
    if second > 60 {
        return None;
    }
    let mut millis: u64 = 0;
    if let Some(frac) = fraction {
        if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut digits: String = frac.chars().take(3).collect();
        while digits.len() < 3 {
            digits.push('0');
        }
        millis = digits.parse().ok()?;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour as i64 * 3_600 + minute as i64 * 60 + second as i64)?
        .checked_sub(offset_secs)?;
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1_000)?.checked_add(millis)
}

fn parse_offset_secs(raw: &str) -> Option<i64> {
    let sign = match raw.as_bytes().first()? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let body = &raw[1..];
    let (hours_text, minutes_text) = if body.len() == 5 && body.as_bytes()[2] == b':' {
        (&body[0..2], &body[3..5])
    } else if body.len() == 4 {
        (&body[0..2], &body[2..4])
    } else {
        return None;
    };
    let hours: i64 = hours_text.parse().ok()?;
    let minutes: i64 = minutes_text.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::{parse_quota_status, parse_rfc3339_ms, QuotaMeter, QuotaPool};
    use serde_json::json;

    #[test]
    fn standard_quota_status_decodes_pools_and_meters() {
        let raw = json!({
            "pools": [
                {
                    "poolId": "glm",
                    "label": "GLM Coding Plan",
                    "description": "pro",
                    "state": "available",
                    "meters": [{
                        "meterId": "token_5h",
                        "label": "5h",
                        "usedPercent": 12.5,
                        "used": 125,
                        "limit": 1000,
                        "unit": "tokens",
                        "window": "PT5H",
                        "resetsAt": "2026-12-24T10:00:00.000Z",
                        "status": "ok",
                    }],
                },
                {
                    "poolId": "opencode",
                    "label": "Opencode Go",
                    "state": "unavailable",
                    "description": "sign in required",
                    "meters": [],
                },
            ],
            // The private extra rides along on the real answer; the standard
            // lane does not read it.
            "_meta": { "zcode": { "usageStats": {
                "glm": { "kind": "success", "level": "pro", "items": [] },
            } } },
        });
        let pools = parse_quota_status(&raw);
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].pool_id, "glm");
        assert_eq!(pools[0].description.as_deref(), Some("pro"));
        assert_eq!(pools[0].meters[0].meter_id, "token_5h");
        assert_eq!(pools[0].meters[0].used_percent, Some(12.5));
        assert_eq!(pools[0].meters[0].used, Some(125.0));
        assert_eq!(pools[0].meters[0].limit, Some(1000.0));
        assert_eq!(
            pools[0].meters[0].resets_at_ms(),
            Some(1_798_106_400_000)
        );
        assert_eq!(pools[1].state.as_deref(), Some("unavailable"));
        assert!(pools[1].meters.is_empty());
    }

    #[test]
    fn standard_quota_status_skips_malformed_entries_and_reads_no_pools_array_as_none() {
        let raw = json!({
            "pools": [
                { "label": "no id" },
                {
                    "poolId": "p1",
                    "meters": [
                        { "label": "no id" },
                        { "meterId": "m1", "usedPercent": "not a number" },
                    ],
                },
            ],
        });
        let pools = parse_quota_status(&raw);
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].pool_id, "p1");
        assert_eq!(pools[0].meters.len(), 1);
        assert_eq!(pools[0].meters[0].meter_id, "m1");
        assert_eq!(pools[0].meters[0].used_percent, None);

        // No `pools` array is no pools — the snapshot is still the standard
        // one, so nothing else on the answer stands in for it.
        assert!(parse_quota_status(&json!({})).is_empty());
        assert!(parse_quota_status(&json!({ "pools": {} })).is_empty());
        assert!(parse_quota_status(&json!({
            "_meta": { "zcode": { "usageStats": { "glm": { "kind": "success" } } } }
        }))
        .is_empty());
    }

    #[test]
    fn standard_quota_types_round_trip_camel_case() {
        let pools = vec![QuotaPool {
                pool_id: "glm".to_string(),
                label: Some("GLM Coding Plan".to_string()),
                description: Some("pro".to_string()),
                state: Some("available".to_string()),
                meters: vec![QuotaMeter {
                    meter_id: "token_5h".to_string(),
                    label: Some("5h".to_string()),
                    used_percent: Some(12.5),
                    used: Some(125.0),
                    limit: Some(1000.0),
                    remaining: Some(875.0),
                    unit: Some("tokens".to_string()),
                    window: Some("PT5H".to_string()),
                    resets_at: Some("2026-12-24T10:00:00.000Z".to_string()),
                    status: Some("ok".to_string()),
                }],
            }];
        let value = serde_json::to_value(&pools).expect("serialize");
        assert_eq!(value[0]["poolId"], "glm");
        assert_eq!(value[0]["meters"][0]["meterId"], "token_5h");
        assert_eq!(value[0]["meters"][0]["usedPercent"], 12.5);
        let back: Vec<QuotaPool> = serde_json::from_value(value).expect("decode");
        assert_eq!(back, pools);
    }

    #[test]
    fn rfc3339_timestamps_parse_with_offsets_and_fractions() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("2026-12-24T10:00:00.000Z"), Some(1_798_106_400_000));
        assert_eq!(parse_rfc3339_ms("2026-12-24T18:00:00+08:00"), Some(1_798_106_400_000));
        assert_eq!(parse_rfc3339_ms("2026-12-24T10:00:00.5Z"), Some(1_798_106_400_500));
        assert_eq!(parse_rfc3339_ms("2026-12-24T05:00:00-05:00"), Some(1_798_106_400_000));
        assert_eq!(parse_rfc3339_ms("not a timestamp"), None);
        assert_eq!(parse_rfc3339_ms("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-24"), None);
        assert_eq!(parse_rfc3339_ms("1969-12-31T23:59:59Z"), None);
    }
}

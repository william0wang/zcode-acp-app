//! The account quota card — the port of `src/components/QuotaSection.tsx`,
//! rendered as the quota DRAWER's body (the rail gauge's surface):
//!
//! - hub-level data (`quota/status` or the `/api/quota` REST fallback), never
//!   session-scoped — the drawer and the plan page paint the same driver
//!   state, and a refresh from either repaints both;
//! - one row implementation shared with the plan page
//!   (`quota_page::quota_bar_row_f64`), so the surfaces cannot drift apart;
//! - the standard `quota/status` pools in the bridge's display order (one
//!   section per pool, one row per meter); the legacy combined sections on
//!   the REST fallback only;
//! - status prose for the non-success kinds, verbatim from the CLI card.
//!
//! Hidden entirely until the first read answers (TS `if (!quotaUnavailable
//! && !usageStats) return null`); the drawer's open kicks that read (the TS
//! mount effect).

use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, div, px};
use gpui_kit::component::Theme;
use gpui_kit::*;
use protocol::quota::{AccountUsageStats, AntigravityGroup, QuotaMeter, QuotaPool};
use rust_i18n::t;

use crate::local_time::fmt_stamp;
use crate::quota_page::{faint, quota_bar_row, quota_bar_row_f64};
use crate::runtime::QuotaCardView;
use crate::ui_prefs::ui_text;

/// Status lines, verbatim from the CLI card's non-success prose (TS
/// `GLM_STATUS`).
fn glm_status(kind: &str) -> &'static str {
    match kind {
        "auth_error" => "🔒 Quota auth expired — re-login in the ZCode app",
        "rate_limited" => "⏳ Quota service busy, try again shortly",
        _ => "⚠ Quota info unavailable",
    }
}

/// TS `GO_STATUS`.
fn go_status(kind: &str) -> &'static str {
    match kind {
        "auth_error" => "auth expired — refresh your opencode.ai cookie",
        _ => "unavailable",
    }
}

/// TS `OC_STATUS` (the CLI card's Ollama Cloud prose).
fn oc_status(kind: &str) -> &'static str {
    match kind {
        "auth_error" => "auth expired — refresh your Ollama Cloud API key",
        _ => "unavailable",
    }
}

fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// TS `SectionLabel`: the uppercase tracking caption; `divided` draws the
/// top rule between provider sections.
fn section_label(theme: &Theme, title: String, divided: bool) -> AnyElement {
    div()
        .px(px(16.))
        .pt(px(12.))
        .pb(px(2.))
        .when(divided, |this| this.mt(px(8.)).border_t_1().border_color(theme.border))
        .text_size(ui_text(12.))
        .text_color(faint(theme))
        .child(title.to_uppercase())
        .into_any_element()
}

/// The non-success status line under a section label.
fn status_line(theme: &Theme, text: &str) -> AnyElement {
    div()
        .px(px(16.))
        .py(px(4.))
        .text_size(ui_text(13.))
        .text_color(faint(theme))
        .child(text.to_string())
        .into_any_element()
}

/// A model group's name above its rows — only when the section has more than
/// one group (TS `AntigravitySection`).
fn group_caption(theme: &Theme, name: &str) -> AnyElement {
    div()
        .px(px(16.))
        .pt(px(4.))
        .text_size(ui_text(12.))
        .text_color(theme.muted_foreground)
        .child(name.to_string())
        .into_any_element()
}

/// The card reads the Gemini family only — the third-party group ("Claude
/// and GPT models") shares the same windows and is noise on the quota card.
/// An upstream rename that matches nothing keeps everything: better all
/// groups than an empty section.
fn gemini_groups(groups: &[AntigravityGroup]) -> Vec<&AntigravityGroup> {
    let gemini: Vec<_> = groups
        .iter()
        .filter(|g| g.name.to_lowercase().contains("gemini"))
        .collect();
    if gemini.is_empty() {
        groups.iter().collect()
    } else {
        gemini
    }
}

/// Antigravity's groups on the standard `quota/status` snapshot:
/// `antigravity:<group>`, the group's name the label.
const ANTIGRAVITY_POOL_PREFIX: &str = "antigravity:";

/// The same rule for the standard pools: of the `antigravity:<group>` pools
/// the Gemini family alone, every other provider's pool untouched.
fn gemini_pools(pools: &[QuotaPool]) -> Vec<&QuotaPool> {
    let is_group = |p: &QuotaPool| p.pool_id.starts_with(ANTIGRAVITY_POOL_PREFIX);
    let groups: Vec<&QuotaPool> = pools.iter().filter(|p| is_group(p)).collect();
    if groups.is_empty() {
        return pools.iter().collect();
    }
    let gemini: Vec<&QuotaPool> = groups
        .iter()
        .copied()
        .filter(|p| p.label.as_deref().unwrap_or(&p.pool_id).to_lowercase().contains("gemini"))
        .collect();
    let kept = if gemini.is_empty() { groups } else { gemini };
    pools.iter().filter(|p| !is_group(p) || kept.contains(p)).collect()
}

/// The standard `quota/status` allowance (TS `QuotaPools`): one section per
/// pool in display order, one row per meter, every value optional. An
/// unavailable pool replaces its rows with its reason line.
fn render_pools(theme: &Theme, pools: &[QuotaPool]) -> Vec<AnyElement> {
    let mut out = Vec::new();
    for (index, pool) in gemini_pools(pools).into_iter().enumerate() {
        out.push(section_label(theme, pool_title(pool), index > 0));
        let mut section = div()
            .id(gpui::SharedString::from(format!("quota-card-pool-{index}")))
            .test_support()
            .flex()
            .flex_col();
        if pool.state.as_deref() == Some("unavailable") {
            section = section.child(status_line(
                theme,
                pool.description.as_deref().unwrap_or(""),
            ));
        } else {
            for meter in &pool.meters {
                section = section.child(meter_row(theme, meter));
            }
        }
        out.push(section.into_any_element());
    }
    out
}

/// A pool's section title (TS `QuotaPools`): `label ?? poolId`, with the
/// capitalised description for an available/exhausted pool, else the
/// `exhausted` fallback.
fn pool_title(pool: &QuotaPool) -> String {
    let label = pool.label.as_deref().unwrap_or(&pool.pool_id);
    match pool.state.as_deref() {
        Some("available") | Some("exhausted") => match pool
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
        {
            Some(description) => format!("{label} · {}", capitalise(description)),
            None if pool.state.as_deref() == Some("exhausted") => {
                format!("{label} · exhausted")
            }
            None => label.to_string(),
        },
        _ => label.to_string(),
    }
}

/// One standard meter row (TS `QuotaRow` from `QuotaPools`): only what the
/// bridge reported (`used / limit` when both are present).
fn meter_row(theme: &Theme, meter: &QuotaMeter) -> AnyElement {
    let counts = match (meter.used, meter.limit) {
        (Some(used), Some(limit)) => Some((used, limit)),
        _ => None,
    };
    div()
        .id(SharedString::from(format!(
            "quota-card-meter-{}",
            meter.meter_id
        )))
        .test_support()
        .child(quota_bar_row_f64(
            theme,
            meter.label.as_deref().unwrap_or(&meter.meter_id),
            meter.used_percent.unwrap_or(0.0),
            meter.resets_at_ms(),
            counts,
        ))
        .into_any_element()
}

/// The provider sections (TS QuotaSection's success branch).
fn render_sections(theme: &Theme, usage: &AccountUsageStats) -> Vec<AnyElement> {
    let mut out = Vec::new();

    // GLM Coding Plan — always present (the plan this product is for).
    let glm_title = match usage.glm.level.as_deref().filter(|l| !l.is_empty()) {
        Some(level) => format!("GLM Coding Plan · {}", capitalise(level)),
        None => "GLM Coding Plan".to_string(),
    };
    out.push(section_label(theme, glm_title, false));
    let mut glm = div().id("quota-card-glm").test_support().flex().flex_col();
    if usage.glm.kind == "success" {
        for it in usage.glm.items.iter().flatten() {
            // CLI parity: only the MCP limit renders its absolute
            // used/total; every other row stays on `NN%`.
            let counts = match (it.used_count, it.total_count) {
                (Some(used), Some(total)) if it.key == "mcp" => Some((used, total)),
                _ => None,
            };
            glm = glm.child(quota_bar_row(
                theme,
                &it.label,
                it.used_percent,
                it.next_reset_time,
                counts,
            ));
        }
    } else {
        glm = glm.child(status_line(theme, glm_status(&usage.glm.kind)));
    }
    out.push(glm.into_any_element());

    if usage.opencode.kind != "not_configured" {
        out.push(section_label(theme, "Opencode Go".to_string(), true));
        let mut go = div().id("quota-card-go").test_support().flex().flex_col();
        if usage.opencode.kind == "success" {
            for w in usage.opencode.windows.iter().flatten() {
                go = go.child(quota_bar_row(
                    theme,
                    &w.label,
                    w.usage_percent,
                    Some(w.resets_at),
                    None,
                ));
            }
        } else {
            go = go.child(status_line(theme, go_status(&usage.opencode.kind)));
        }
        out.push(go.into_any_element());
    }

    if let Some(oc) = usage.ollama.as_ref().filter(|o| o.kind != "not_configured") {
        out.push(section_label(theme, "Ollama Cloud".to_string(), true));
        let mut ollama = div().id("quota-card-ollama").test_support().flex().flex_col();
        if oc.kind == "success" {
            for w in oc.windows.iter().flatten() {
                ollama = ollama.child(quota_bar_row(
                    theme,
                    &w.label,
                    w.usage_percent,
                    w.resets_at,
                    None,
                ));
            }
        } else {
            ollama = ollama.child(status_line(theme, oc_status(&oc.kind)));
        }
        out.push(ollama.into_any_element());
    }

    // Antigravity (bridge 0.105) — the engine's own limits, one row per
    // limit window; TS `AntigravitySection`.
    if let Some(ag) = usage
        .antigravity
        .as_ref()
        .filter(|a| a.kind != "not_configured")
    {
        out.push(section_label(theme, "Antigravity".to_string(), true));
        let mut antigravity = div()
            .id("quota-card-antigravity")
            .test_support()
            .flex()
            .flex_col();
        if ag.kind == "success" {
            let groups = gemini_groups(ag.groups.as_deref().unwrap_or_default());
            for g in &groups {
                // A caption per group only when there is more than one: the
                // rows then need saying whose they are.
                if groups.len() > 1 {
                    antigravity = antigravity.child(group_caption(theme, &g.name));
                }
                for b in &g.buckets {
                    antigravity = antigravity.child(quota_bar_row(
                        theme,
                        &b.label,
                        b.usage_percent,
                        b.resets_at,
                        None,
                    ));
                }
            }
        } else {
            antigravity = antigravity.child(status_line(theme, "unavailable"));
        }
        out.push(antigravity.into_any_element());
    }

    out
}

/// The quota DRAWER's body (the rail gauge's surface): the mobile side
/// panels' card scaled up to a drawer — every provider section the hub
/// reports, the unavailable note, and the last-refresh footer. The drawer
/// frame (workbench `render_drawer`) owns the title and the refresh control.
pub(crate) fn render_quota_drawer_body(view: &QuotaCardView, theme: &Theme) -> AnyElement {
    let mut body = div()
        .id("quota-drawer-body")
        .test_support()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .pb_4();
    if view.quota_unavailable {
        body = body.child(status_line(theme, &t!("quota.unavailable").into_owned()));
    } else if let Some(pools) = view.pools.as_ref() {
        body = body.children(render_pools(theme, pools));
    } else if let Some(usage) = view.usage.as_ref() {
        body = body.children(render_sections(theme, usage));
    } else {
        // Nothing answered yet — the drawer's open kicked the read (the TS
        // mount effect); the frame's quiet stand-in until it lands.
        body = body.child(status_line(theme, &t!("zconfig.loading").into_owned()));
    }
    if let Some(at) = view.usage_stats_at {
        body = body.child(
            div()
                .id("quota-drawer-updated")
                .test_support()
                .px(px(16.))
                .pt(px(12.))
                .pb(px(8.))
                .text_size(ui_text(10.))
                .font_family(theme.mono_font_family.clone())
                .text_color(faint(theme))
                .child(format!("{} {}", t!("quota.updated"), fmt_stamp(at))),
        );
    }
    body.into_any_element()
}

#[cfg(test)]
mod tests {
    use protocol::quota::{AntigravityBucket, AntigravityGroup, QuotaMeter, QuotaPool};

    use super::{gemini_groups, gemini_pools, pool_title};

    fn group(name: &str) -> AntigravityGroup {
        AntigravityGroup {
            name: name.to_string(),
            description: None,
            buckets: vec![AntigravityBucket {
                id: format!("{}-weekly", name.to_lowercase()),
                window: "weekly".to_string(),
                label: "Week".to_string(),
                usage_percent: 0.,
                resets_at: None,
            }],
        }
    }

    fn pool(state: Option<&str>, description: Option<&str>) -> QuotaPool {
        QuotaPool {
            pool_id: "glm".into(),
            label: Some("GLM Coding Plan".into()),
            description: description.map(str::to_string),
            state: state.map(str::to_string),
            meters: vec![QuotaMeter {
                meter_id: "token_5h".into(),
                label: Some("5h".into()),
                used_percent: Some(12.5),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn keeps_the_gemini_family_and_drops_the_third_party_group() {
        let all = vec![group("Gemini Models"), group("Claude and GPT models")];
        let kept = gemini_groups(&all);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "Gemini Models");
    }

    #[test]
    fn keeps_every_group_when_none_of_them_is_gemini() {
        let all = vec![group("Claude and GPT models")];
        let kept = gemini_groups(&all);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "Claude and GPT models");
    }

    #[test]
    fn keeps_the_gemini_family_alone_in_the_standard_pools() {
        let pool = |id: &str, label: &str| QuotaPool {
            pool_id: id.into(),
            label: Some(label.into()),
            ..Default::default()
        };
        let pools = vec![
            pool("glm", "GLM Coding Plan"),
            pool("antigravity:Gemini Models", "Gemini Models"),
            pool(
                "antigravity:Claude and GPT models",
                "Claude and GPT models",
            ),
        ];
        let ids: Vec<&str> = gemini_pools(&pools)
            .iter()
            .map(|p| p.pool_id.as_str())
            .collect();
        assert_eq!(ids, ["glm", "antigravity:Gemini Models"]);

        // An upstream rename that matches nothing keeps every group; a
        // snapshot without groups passes through untouched.
        let renamed = vec![
            pool("antigravity:Claude and GPT models", "Claude and GPT models"),
            pool("antigravity:Other models", "Other models"),
        ];
        assert_eq!(gemini_pools(&renamed).len(), 2);
        let plain = vec![pool("glm", "GLM Coding Plan"), pool("ollama", "Ollama Cloud")];
        assert_eq!(gemini_pools(&plain).len(), 2);
    }

    #[test]
    fn pool_titles_follow_label_description_and_state() {
        assert_eq!(
            pool_title(&pool(Some("available"), Some("pro"))),
            "GLM Coding Plan · Pro"
        );
        assert_eq!(pool_title(&pool(Some("available"), None)), "GLM Coding Plan");
        // Exhausted without a description carries the explicit fallback;
        // an unavailable pool keeps its bare label (its description is the
        // status line below the heading).
        assert_eq!(
            pool_title(&pool(Some("exhausted"), None)),
            "GLM Coding Plan · exhausted"
        );
        assert_eq!(
            pool_title(&pool(Some("unavailable"), Some("sign in required"))),
            "GLM Coding Plan"
        );
        let unlabeled = QuotaPool {
            pool_id: "opencode".into(),
            meters: vec![QuotaMeter {
                meter_id: "rolling".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(pool_title(&unlabeled), "opencode");
    }
}

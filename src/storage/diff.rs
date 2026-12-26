use crate::sensors::fps::FpsSessionSummary;
use crate::storage::analyze::{HitchSpike, HitchSummary, MetricStats, SummaryReport};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FpsFieldDiff {
    pub a: f64,
    pub b: f64,
    pub delta: f64,
    pub pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HitchFieldDiff {
    pub a: u64,
    pub b: u64,
    pub delta: i64,
    pub pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FpsDiff {
    pub fps_avg: FpsFieldDiff,
    pub fps_med: FpsFieldDiff,
    pub fps_p10: FpsFieldDiff,
    pub fps_1pct_low: FpsFieldDiff,
    pub fps_0_1pct_low: FpsFieldDiff,
    pub frametime_ms_p99: FpsFieldDiff,
    pub hitches_50ms: HitchFieldDiff,
    pub hitches_100ms: HitchFieldDiff,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TopHitchesDiff {
    pub count_a: usize,
    pub count_b: usize,
    pub count_delta: i64,
    pub worst_ms_a: Option<f64>,
    pub worst_ms_b: Option<f64>,
    pub worst_ms_delta: Option<f64>,
    pub worst_t_s_a: Option<f64>,
    pub worst_t_s_b: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HitchClustersDiff {
    pub cluster_count_a: usize,
    pub cluster_count_b: usize,
    pub cluster_count_delta: i64,
    pub hitch_ticks_50ms_a: usize,
    pub hitch_ticks_50ms_b: usize,
    pub hitch_ticks_50ms_delta: i64,
    pub hitch_ticks_100ms_a: usize,
    pub hitch_ticks_100ms_b: usize,
    pub hitch_ticks_100ms_delta: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MetricDiff {
    pub med_a: f64,
    pub med_b: f64,
    pub med_delta: f64,
    pub med_pct: Option<f64>,
    pub p90_a: f64,
    pub p90_b: f64,
    pub p90_delta: f64,
    pub max_a: f64,
    pub max_b: f64,
    pub max_delta: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    pub label_a: String,
    pub label_b: String,
    pub duration_a_s: f64,
    pub duration_b_s: f64,
    pub samples_a: usize,
    pub samples_b: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_diff: Option<FpsDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_hitches_diff: Option<TopHitchesDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hitch_clusters_diff: Option<HitchClustersDiff>,
    pub metrics_diff: BTreeMap<String, MetricDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only_in_a: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only_in_b: Vec<String>,
    pub verdict: Vec<String>,
}

#[inline]
fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

#[inline]
fn pct_change(a: f64, b: f64) -> Option<f64> {
    if a.is_finite() && b.is_finite() && a.abs() > 1e-9 {
        Some(round1(((b - a) / a) * 100.0))
    } else {
        None
    }
}

#[inline]
fn fps_field_diff(a: f64, b: f64) -> FpsFieldDiff {
    FpsFieldDiff {
        a: round1(a),
        b: round1(b),
        delta: round1(b - a),
        pct: pct_change(a, b),
    }
}

#[inline]
fn hitch_field_diff(a: u64, b: u64) -> HitchFieldDiff {
    let delta = (b as i128 - a as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let pct = if a > 0 {
        Some(round1(((b as f64 - a as f64) / a as f64) * 100.0))
    } else {
        None
    };
    HitchFieldDiff { a, b, delta, pct }
}

fn build_fps_diff(a: &FpsSessionSummary, b: &FpsSessionSummary) -> FpsDiff {
    FpsDiff {
        fps_avg: fps_field_diff(a.fps_avg, b.fps_avg),
        fps_med: fps_field_diff(a.fps_med, b.fps_med),
        fps_p10: fps_field_diff(a.fps_p10, b.fps_p10),
        fps_1pct_low: fps_field_diff(a.fps_1pct_low, b.fps_1pct_low),
        fps_0_1pct_low: fps_field_diff(a.fps_0_1pct_low, b.fps_0_1pct_low),
        frametime_ms_p99: fps_field_diff(a.frametime_ms_p99, b.frametime_ms_p99),
        hitches_50ms: hitch_field_diff(a.hitches_50ms, b.hitches_50ms),
        hitches_100ms: hitch_field_diff(a.hitches_100ms, b.hitches_100ms),
    }
}

fn worst_hitch(hitches: &[HitchSpike]) -> Option<&HitchSpike> {
    hitches.iter().max_by(|x, y| {
        x.frame_ms_max
            .total_cmp(&y.frame_ms_max)
            .then_with(|| y.t_s.total_cmp(&x.t_s))
    })
}

fn build_top_hitches_diff(a: &[HitchSpike], b: &[HitchSpike]) -> Option<TopHitchesDiff> {
    if a.is_empty() && b.is_empty() {
        return None;
    }
    let count_a = a.len();
    let count_b = b.len();
    let count_delta =
        (count_b as i128 - count_a as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let wa = worst_hitch(a);
    let wb = worst_hitch(b);
    let worst_ms_a = wa.map(|h| round1(h.frame_ms_max));
    let worst_ms_b = wb.map(|h| round1(h.frame_ms_max));
    let worst_ms_delta = match (worst_ms_a, worst_ms_b) {
        (Some(x), Some(y)) => Some(round1(y - x)),
        _ => None,
    };
    Some(TopHitchesDiff {
        count_a,
        count_b,
        count_delta,
        worst_ms_a,
        worst_ms_b,
        worst_ms_delta,
        worst_t_s_a: wa.map(|h| round1(h.t_s)),
        worst_t_s_b: wb.map(|h| round1(h.t_s)),
    })
}

fn build_hitch_clusters_diff(
    a: Option<&HitchSummary>,
    b: Option<&HitchSummary>,
) -> Option<HitchClustersDiff> {
    if a.is_none() && b.is_none() {
        return None;
    }
    let ca = a.map(|h| h.cluster_count).unwrap_or(0);
    let cb = b.map(|h| h.cluster_count).unwrap_or(0);
    let t50_a = a.map(|h| h.hitch_ticks_50ms).unwrap_or(0);
    let t50_b = b.map(|h| h.hitch_ticks_50ms).unwrap_or(0);
    let t100_a = a.map(|h| h.hitch_ticks_100ms).unwrap_or(0);
    let t100_b = b.map(|h| h.hitch_ticks_100ms).unwrap_or(0);
    let delta = |x: usize, y: usize| -> i64 {
        (y as i128 - x as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    };
    Some(HitchClustersDiff {
        cluster_count_a: ca,
        cluster_count_b: cb,
        cluster_count_delta: delta(ca, cb),
        hitch_ticks_50ms_a: t50_a,
        hitch_ticks_50ms_b: t50_b,
        hitch_ticks_50ms_delta: delta(t50_a, t50_b),
        hitch_ticks_100ms_a: t100_a,
        hitch_ticks_100ms_b: t100_b,
        hitch_ticks_100ms_delta: delta(t100_a, t100_b),
    })
}

fn build_metric_diff(a: &MetricStats, b: &MetricStats) -> MetricDiff {
    MetricDiff {
        med_a: round1(a.med),
        med_b: round1(b.med),
        med_delta: round1(b.med - a.med),
        med_pct: pct_change(a.med, b.med),
        p90_a: round1(a.p90),
        p90_b: round1(b.p90),
        p90_delta: round1(b.p90 - a.p90),
        max_a: round1(a.max),
        max_b: round1(b.max),
        max_delta: round1(b.max - a.max),
    }
}

fn push_fps_verdict(
    verdict: &mut Vec<String>,
    name: &str,
    d: &FpsFieldDiff,
    higher_is_better: bool,
    min_pct: f64,
    min_abs: f64,
    unit: &str,
) {
    let sig = match d.pct {
        Some(p) => p.abs() >= min_pct && d.delta.abs() >= min_abs,
        None => d.delta.abs() >= min_abs,
    };
    if !sig {
        return;
    }
    let improved = if higher_is_better {
        d.delta > 0.0
    } else {
        d.delta < 0.0
    };
    let tag = if improved { "improved" } else { "regressed" };
    if let Some(p) = d.pct {
        verdict.push(format!("{name} {p:+.1}% ({tag})"));
    } else {
        verdict.push(format!("{name} {:+.1} {unit} ({tag})", d.delta));
    }
}

fn push_hitch_verdict(verdict: &mut Vec<String>, name: &str, d: &HitchFieldDiff) {
    if d.delta == 0 {
        return;
    }
    let tag = if d.delta < 0 { "improved" } else { "regressed" };
    verdict.push(format!("{name} {:+} ({tag})", d.delta));
}

struct MetricVerdictRule {
    key: &'static str,
    unit: &'static str,
    higher_is_better: bool,
    min_abs: f64,
    min_pct: f64,
}

const METRIC_VERDICT_RULES: &[MetricVerdictRule] = &[
    MetricVerdictRule { key: "card_used_mb", unit: "MB", higher_is_better: false, min_abs: 32.0, min_pct: 3.0 },
    MetricVerdictRule { key: "target_local_mb", unit: "MB", higher_is_better: false, min_abs: 32.0, min_pct: 3.0 },
    MetricVerdictRule { key: "target_shared_mb", unit: "MB", higher_is_better: false, min_abs: 32.0, min_pct: 5.0 },
    MetricVerdictRule { key: "target_ram_ws_mb", unit: "MB", higher_is_better: false, min_abs: 64.0, min_pct: 5.0 },
    MetricVerdictRule { key: "target_ram_pm_mb", unit: "MB", higher_is_better: false, min_abs: 64.0, min_pct: 5.0 },
    MetricVerdictRule { key: "sys_ram_avail_mb", unit: "MB", higher_is_better: true, min_abs: 128.0, min_pct: 5.0 },
    MetricVerdictRule { key: "target_cpu_pct", unit: "%", higher_is_better: false, min_abs: 3.0, min_pct: 10.0 },
    MetricVerdictRule { key: "temp_c", unit: "C", higher_is_better: false, min_abs: 3.0, min_pct: 5.0 },
];

fn build_verdict(
    fps_diff: Option<&FpsDiff>,
    top_hitches_diff: Option<&TopHitchesDiff>,
    hitch_clusters_diff: Option<&HitchClustersDiff>,
    metrics_diff: &BTreeMap<String, MetricDiff>,
    only_in_a: &[String],
    only_in_b: &[String],
) -> Vec<String> {
    let mut verdict = Vec::new();

    if let Some(fps) = fps_diff {
        push_fps_verdict(&mut verdict, "fps_avg", &fps.fps_avg, true, 2.0, 1.0, "fps");
        push_fps_verdict(&mut verdict, "fps_med", &fps.fps_med, true, 2.0, 1.0, "fps");
        push_fps_verdict(&mut verdict, "fps_p10", &fps.fps_p10, true, 2.0, 1.0, "fps");
        push_fps_verdict(&mut verdict, "fps_1pct_low", &fps.fps_1pct_low, true, 2.0, 1.0, "fps");
        push_fps_verdict(&mut verdict, "fps_0_1pct_low", &fps.fps_0_1pct_low, true, 2.0, 1.0, "fps");
        push_fps_verdict(&mut verdict, "frametime_ms_p99", &fps.frametime_ms_p99, false, 5.0, 1.0, "ms");
        push_hitch_verdict(&mut verdict, "hitches_50ms", &fps.hitches_50ms);
        push_hitch_verdict(&mut verdict, "hitches_100ms", &fps.hitches_100ms);
    } else if let Some(fps_m) = metrics_diff.get("fps") {
        let d = FpsFieldDiff {
            a: fps_m.med_a,
            b: fps_m.med_b,
            delta: fps_m.med_delta,
            pct: fps_m.med_pct,
        };
        push_fps_verdict(&mut verdict, "fps med", &d, true, 2.0, 1.0, "fps");
    }

    if let Some(th) = top_hitches_diff {
        if th.count_delta != 0 {
            let tag = if th.count_delta < 0 { "improved" } else { "regressed" };
            verdict.push(format!("top_hitches count {:+} ({tag})", th.count_delta));
        }
        if let Some(d) = th.worst_ms_delta {
            if d.abs() >= 5.0 {
                let tag = if d < 0.0 { "improved" } else { "regressed" };
                verdict.push(format!("worst_hitch_ms {d:+.1} ms ({tag})"));
            }
        } else if th.worst_ms_a.is_none() {
            if let Some(wb) = th.worst_ms_b {
                verdict.push(format!("worst_hitch_ms {wb:.1} ms (regressed)"));
            }
        } else if let Some(wa) = th.worst_ms_a {
            verdict.push(format!("worst_hitch_ms cleared from {wa:.1} ms (improved)"));
        }
    }

    if let Some(hc) = hitch_clusters_diff {
        if hc.cluster_count_delta != 0 {
            let tag = if hc.cluster_count_delta < 0 {
                "improved"
            } else {
                "regressed"
            };
            verdict.push(format!(
                "hitch_clusters {:+} ({tag})",
                hc.cluster_count_delta
            ));
        }
    }

    for rule in METRIC_VERDICT_RULES {
        if let Some(m) = metrics_diff.get(rule.key) {
            let sig = match m.med_pct {
                Some(p) => m.med_delta.abs() >= rule.min_abs && p.abs() >= rule.min_pct,
                None => m.med_delta.abs() >= rule.min_abs,
            };
            if sig {
                let improved = if rule.higher_is_better {
                    m.med_delta > 0.0
                } else {
                    m.med_delta < 0.0
                };
                let tag = if improved { "improved" } else { "regressed" };
                verdict.push(format!(
                    "{} med {:+.1} {} ({tag})",
                    rule.key, m.med_delta, rule.unit
                ));
            }
        }
    }

    if !only_in_a.is_empty() || !only_in_b.is_empty() {
        let mut msg = String::from("partial channel profile (");
        if !only_in_a.is_empty() {
            msg.push_str("only_in_a=[");
            for (i, k) in only_in_a.iter().enumerate() {
                if i > 0 {
                    msg.push_str(", ");
                }
                msg.push_str(k);
            }
            msg.push(']');
        }
        if !only_in_b.is_empty() {
            if !only_in_a.is_empty() {
                msg.push_str("; ");
            }
            msg.push_str("only_in_b=[");
            for (i, k) in only_in_b.iter().enumerate() {
                if i > 0 {
                    msg.push_str(", ");
                }
                msg.push_str(k);
            }
            msg.push(']');
        }
        msg.push(')');
        verdict.push(msg);
    }

    if verdict.is_empty() {
        verdict.push("no significant change".to_string());
    }

    verdict
}

pub fn build_diff(
    a: &SummaryReport,
    b: &SummaryReport,
    label_a: &str,
    label_b: &str,
) -> DiffReport {
    let fps_diff = match (a.fps.as_ref(), b.fps.as_ref()) {
        (Some(fa), Some(fb)) => Some(build_fps_diff(fa, fb)),
        _ => None,
    };

    let top_hitches_diff = build_top_hitches_diff(&a.top_hitches, &b.top_hitches);
    let hitch_clusters_diff =
        build_hitch_clusters_diff(a.hitch_summary.as_ref(), b.hitch_summary.as_ref());

    let mut metrics_diff = BTreeMap::new();
    let mut only_in_a = Vec::new();
    let mut only_in_b = Vec::new();

    if a.fps.is_some() && b.fps.is_none() {
        only_in_a.push("fps_session".to_string());
    } else if a.fps.is_none() && b.fps.is_some() {
        only_in_b.push("fps_session".to_string());
    }

    for (k, sa) in &a.metrics {
        if let Some(sb) = b.metrics.get(k) {
            metrics_diff.insert(k.clone(), build_metric_diff(sa, sb));
        } else {
            only_in_a.push(k.clone());
        }
    }
    for k in b.metrics.keys() {
        if !a.metrics.contains_key(k) {
            only_in_b.push(k.clone());
        }
    }

    let verdict = build_verdict(
        fps_diff.as_ref(),
        top_hitches_diff.as_ref(),
        hitch_clusters_diff.as_ref(),
        &metrics_diff,
        &only_in_a,
        &only_in_b,
    );

    DiffReport {
        label_a: label_a.to_string(),
        label_b: label_b.to_string(),
        duration_a_s: round1(a.duration_s),
        duration_b_s: round1(b.duration_s),
        samples_a: a.samples,
        samples_b: b.samples,
        fps_diff,
        top_hitches_diff,
        hitch_clusters_diff,
        metrics_diff,
        only_in_a,
        only_in_b,
        verdict,
    }
}

struct OptPct(Option<f64>);

impl std::fmt::Display for OptPct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(p) => write!(f, "{p:+.1}%"),
            None => f.write_str("-"),
        }
    }
}

struct OptSpike(Option<f64>, Option<f64>);

impl std::fmt::Display for OptSpike {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.0, self.1) {
            (Some(m), Some(t)) => write!(f, "{m:.1} (t={t:.1}s)"),
            (Some(m), None) => write!(f, "{m:.1}"),
            _ => f.write_str("-"),
        }
    }
}

struct OptSigned(Option<f64>);

impl std::fmt::Display for OptSigned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(d) => write!(f, "{d:+.1}"),
            None => f.write_str("-"),
        }
    }
}

struct SanitizedCell<'a>(&'a str);

impl std::fmt::Display for SanitizedCell<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for ch in self.0.chars() {
            if ch == '|' {
                f.write_str("/")?;
            } else {
                write!(f, "{ch}")?;
            }
        }
        Ok(())
    }
}

pub fn format_diff_markdown(diff: &DiffReport) -> String {
    let mut out = String::with_capacity(2048);
    let la = SanitizedCell(&diff.label_a);
    let lb = SanitizedCell(&diff.label_b);

    let _ = writeln!(out, "# IVmon A/B Diff: `{la}` vs `{lb}`");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- **A (`{la}`)**: {:.1}s ({} samples)",
        diff.duration_a_s, diff.samples_a
    );
    let _ = writeln!(
        out,
        "- **B (`{lb}`)**: {:.1}s ({} samples)",
        diff.duration_b_s, diff.samples_b
    );

    if !diff.verdict.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Verdict");
        for v in &diff.verdict {
            let _ = writeln!(out, "- {v}");
        }
    }

    if let Some(ref fps) = diff.fps_diff {
        let _ = writeln!(out);
        let _ = writeln!(out, "## FPS & Frametime");
        let _ = writeln!(out, "| Metric | {la} | {lb} | Delta | Change |");
        let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: |");
        let float_rows = [
            ("fps_avg", &fps.fps_avg),
            ("fps_med", &fps.fps_med),
            ("fps_p10", &fps.fps_p10),
            ("fps_1pct_low", &fps.fps_1pct_low),
            ("fps_0_1pct_low", &fps.fps_0_1pct_low),
            ("frametime_ms_p99", &fps.frametime_ms_p99),
        ];
        for (name, d) in float_rows {
            let _ = writeln!(
                out,
                "| {name} | {:.1} | {:.1} | {:+.1} | {} |",
                d.a,
                d.b,
                d.delta,
                OptPct(d.pct)
            );
        }
        let hitch_rows = [
            ("hitches_50ms", &fps.hitches_50ms),
            ("hitches_100ms", &fps.hitches_100ms),
        ];
        for (name, d) in hitch_rows {
            let _ = writeln!(
                out,
                "| {name} | {} | {} | {:+} | {} |",
                d.a,
                d.b,
                d.delta,
                OptPct(d.pct)
            );
        }
    }

    if let Some(ref th) = diff.top_hitches_diff {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Top Hitches");
        let _ = writeln!(out, "| Metric | {la} | {lb} | Delta |");
        let _ = writeln!(out, "| --- | ---: | ---: | ---: |");
        let _ = writeln!(
            out,
            "| top_hitches_count | {} | {} | {:+} |",
            th.count_a, th.count_b, th.count_delta
        );
        let _ = writeln!(
            out,
            "| worst_spike_ms | {} | {} | {} |",
            OptSpike(th.worst_ms_a, th.worst_t_s_a),
            OptSpike(th.worst_ms_b, th.worst_t_s_b),
            OptSigned(th.worst_ms_delta)
        );
    }

    if let Some(ref hc) = diff.hitch_clusters_diff {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Hitch Clusters");
        let _ = writeln!(out, "| Metric | {la} | {lb} | Delta |");
        let _ = writeln!(out, "| --- | ---: | ---: | ---: |");
        let _ = writeln!(
            out,
            "| cluster_count | {} | {} | {:+} |",
            hc.cluster_count_a, hc.cluster_count_b, hc.cluster_count_delta
        );
        let _ = writeln!(
            out,
            "| hitch_ticks_50ms | {} | {} | {:+} |",
            hc.hitch_ticks_50ms_a, hc.hitch_ticks_50ms_b, hc.hitch_ticks_50ms_delta
        );
        let _ = writeln!(
            out,
            "| hitch_ticks_100ms | {} | {} | {:+} |",
            hc.hitch_ticks_100ms_a, hc.hitch_ticks_100ms_b, hc.hitch_ticks_100ms_delta
        );
    }

    if !diff.metrics_diff.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Metrics");
        let _ = writeln!(
            out,
            "| Metric | Med A | Med B | Med Delta | Med % | P90 A | P90 B | P90 Delta | Max A | Max B | Max Delta |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        for (name, m) in &diff.metrics_diff {
            let _ = writeln!(
                out,
                "| {name} | {:.1} | {:.1} | {:+.1} | {} | {:.1} | {:.1} | {:+.1} | {:.1} | {:.1} | {:+.1} |",
                m.med_a,
                m.med_b,
                m.med_delta,
                OptPct(m.med_pct),
                m.p90_a,
                m.p90_b,
                m.p90_delta,
                m.max_a,
                m.max_b,
                m.max_delta
            );
        }
    } else {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Metrics");
        let _ = writeln!(out, "_No overlapping metrics between A and B._");
    }

    if !diff.only_in_a.is_empty() || !diff.only_in_b.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Unmatched Channels");
        if !diff.only_in_a.is_empty() {
            let _ = write!(out, "- **Only in A (`{la}`)**: ");
            for (i, k) in diff.only_in_a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
            }
            out.push('\n');
        }
        if !diff.only_in_b.is_empty() {
            let _ = write!(out, "- **Only in B (`{lb}`)**: ");
            for (i, k) in diff.only_in_b.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
            }
            out.push('\n');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::analyze::build_summary;
    use crate::storage::codec::{read_vmon, Sample, VmonMeta, VmonWriter, CH_GPU};

    fn make_base_summary(tag: &str) -> SummaryReport {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("ivmon_diff_test_{}_{tag}.vmon", std::process::id()));
        let meta = VmonMeta {
            tool_version: "0.2.1".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: "2023-11-14 22:13:20.000".to_string(),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game.exe".to_string()),
            target_pid: Some(42),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };
        let samples = vec![
            Sample {
                t_ms: 100,
                dt_ms: 100,
                card_used_mb: 4000,
                ..Default::default()
            },
            Sample {
                t_ms: 200,
                dt_ms: 100,
                card_used_mb: 4000,
                ..Default::default()
            },
        ];
        {
            let mut w = VmonWriter::create(&path, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&samples).unwrap();
            w.finish().unwrap();
        }
        let data = read_vmon(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        build_summary(&data, None, None, None)
    }

    #[test]
    fn build_diff_computes_exact_fps_and_metric_deltas_and_verdict() {
        let mut a = make_base_summary("a1");
        a.duration_s = 60.0;
        a.samples = 600;
        a.fps = Some(FpsSessionSummary {
            total_frames: 3600,
            fps_avg: 60.0,
            fps_med: 61.0,
            fps_p10: 55.0,
            fps_1pct_low: 50.0,
            fps_0_1pct_low: 40.0,
            frametime_ms_p99: 20.0,
            hitches_50ms: 2,
            hitches_100ms: 1,
            ..Default::default()
        });
        a.metrics.clear();
        a.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats {
                min: 4400.0,
                p10: 4420.0,
                med: 4500.0,
                avg: 4510.0,
                p90: 4600.0,
                max: 4700.0,
            },
        );

        let mut b = make_base_summary("b1");
        b.duration_s = 60.5;
        b.samples = 605;
        b.fps = Some(FpsSessionSummary {
            total_frames: 3993,
            fps_avg: 66.0,
            fps_med: 67.1,
            fps_p10: 60.5,
            fps_1pct_low: 56.2,
            fps_0_1pct_low: 44.0,
            frametime_ms_p99: 17.0,
            hitches_50ms: 0,
            hitches_100ms: 4,
            ..Default::default()
        });
        b.metrics.clear();
        b.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats {
                min: 4000.0,
                p10: 4020.0,
                med: 4085.0,
                avg: 4090.0,
                p90: 4150.0,
                max: 4200.0,
            },
        );

        let diff = build_diff(&a, &b, "baseline.vmon", "patched.vmon");
        assert_eq!(diff.label_a, "baseline.vmon");
        assert_eq!(diff.label_b, "patched.vmon");
        assert_eq!(diff.duration_a_s, 60.0);
        assert_eq!(diff.duration_b_s, 60.5);
        assert_eq!(diff.samples_a, 600);
        assert_eq!(diff.samples_b, 605);
        assert!(diff.only_in_a.is_empty());
        assert!(diff.only_in_b.is_empty());
        assert!(diff.top_hitches_diff.is_none());

        let fps = diff.fps_diff.as_ref().expect("fps_diff should be Some");
        assert_eq!(
            fps.fps_avg,
            FpsFieldDiff { a: 60.0, b: 66.0, delta: 6.0, pct: Some(10.0) }
        );
        assert_eq!(
            fps.fps_med,
            FpsFieldDiff { a: 61.0, b: 67.1, delta: 6.1, pct: Some(10.0) }
        );
        assert_eq!(
            fps.fps_p10,
            FpsFieldDiff { a: 55.0, b: 60.5, delta: 5.5, pct: Some(10.0) }
        );
        assert_eq!(
            fps.fps_1pct_low,
            FpsFieldDiff { a: 50.0, b: 56.2, delta: 6.2, pct: Some(12.4) }
        );
        assert_eq!(
            fps.fps_0_1pct_low,
            FpsFieldDiff { a: 40.0, b: 44.0, delta: 4.0, pct: Some(10.0) }
        );
        assert_eq!(
            fps.frametime_ms_p99,
            FpsFieldDiff { a: 20.0, b: 17.0, delta: -3.0, pct: Some(-15.0) }
        );
        assert_eq!(
            fps.hitches_50ms,
            HitchFieldDiff { a: 2, b: 0, delta: -2, pct: Some(-100.0) }
        );
        assert_eq!(
            fps.hitches_100ms,
            HitchFieldDiff { a: 1, b: 4, delta: 3, pct: Some(300.0) }
        );

        let card = &diff.metrics_diff["card_used_mb"];
        assert_eq!(
            card,
            &MetricDiff {
                med_a: 4500.0,
                med_b: 4085.0,
                med_delta: -415.0,
                med_pct: Some(-9.2),
                p90_a: 4600.0,
                p90_b: 4150.0,
                p90_delta: -450.0,
                max_a: 4700.0,
                max_b: 4200.0,
                max_delta: -500.0,
            }
        );

        assert!(diff.verdict.contains(&"fps_1pct_low +12.4% (improved)".to_string()));
        assert!(diff.verdict.contains(&"frametime_ms_p99 -15.0% (improved)".to_string()));
        assert!(diff.verdict.contains(&"hitches_50ms -2 (improved)".to_string()));
        assert!(diff.verdict.contains(&"hitches_100ms +3 (regressed)".to_string()));
        assert!(diff.verdict.contains(&"card_used_mb med -415.0 MB (improved)".to_string()));
    }

    #[test]
    fn build_diff_handles_zero_baselines_and_mismatched_profiles_cleanly() {
        let mut a = make_base_summary("a2");
        a.fps = None;
        a.metrics.clear();
        a.metrics.insert(
            "target_shared_mb".to_string(),
            MetricStats { min: 0.0, p10: 0.0, med: 0.0, avg: 0.0, p90: 0.0, max: 0.0 },
        );
        a.metrics.insert(
            "only_in_a".to_string(),
            MetricStats { min: 1.0, p10: 1.0, med: 1.0, avg: 1.0, p90: 1.0, max: 1.0 },
        );

        let mut b = make_base_summary("b2");
        b.fps = Some(FpsSessionSummary { fps_avg: 60.0, ..Default::default() });
        b.metrics.clear();
        b.metrics.insert(
            "target_shared_mb".to_string(),
            MetricStats { min: 0.0, p10: 0.0, med: 50.0, avg: 50.0, p90: 80.0, max: 100.0 },
        );
        b.metrics.insert(
            "only_in_b".to_string(),
            MetricStats { min: 2.0, p10: 2.0, med: 2.0, avg: 2.0, p90: 2.0, max: 2.0 },
        );

        let diff = build_diff(&a, &b, "a", "b");
        assert!(diff.fps_diff.is_none());
        assert_eq!(diff.metrics_diff.len(), 1);
        assert_eq!(diff.only_in_a, vec!["only_in_a".to_string()]);
        assert_eq!(diff.only_in_b, vec!["fps_session".to_string(), "only_in_b".to_string()]);
        let shared = &diff.metrics_diff["target_shared_mb"];
        assert_eq!(shared.med_delta, 50.0);
        assert_eq!(shared.med_pct, None);
        assert!(diff.verdict.contains(&"target_shared_mb med +50.0 MB (regressed)".to_string()));
        assert!(diff.verdict.contains(&"partial channel profile (only_in_a=[only_in_a]; only_in_b=[fps_session, only_in_b])".to_string()));

        let md = format_diff_markdown(&diff);
        assert!(md.contains("## Unmatched Channels"));
        assert!(md.contains("- **Only in A (`a`)**: only_in_a"));
        assert!(md.contains("- **Only in B (`b`)**: fps_session, only_in_b"));

        let same = build_diff(&a, &a, "a", "a");
        assert_eq!(same.verdict, vec!["no significant change".to_string()]);
    }

    #[test]
    fn build_diff_compares_top_hitches_and_renders_markdown() {
        let mut a = make_base_summary("a_hitch");
        a.metrics.clear();
        a.top_hitches = vec![
            HitchSpike { t_s: 12.4, frame_ms_max: 142.5, gpu_util_pct: 99, card_used_mb: 7100 },
            HitchSpike { t_s: 28.0, frame_ms_max: 88.0, gpu_util_pct: 95, card_used_mb: 7050 },
            HitchSpike { t_s: 41.2, frame_ms_max: 60.0, gpu_util_pct: 92, card_used_mb: 7000 },
        ];

        let mut b = make_base_summary("b_hitch");
        b.metrics.clear();
        b.top_hitches = vec![
            HitchSpike { t_s: 5.2, frame_ms_max: 68.0, gpu_util_pct: 94, card_used_mb: 6500 },
        ];

        let diff = build_diff(&a, &b, "before.vmon", "after.vmon");
        assert_eq!(
            diff.top_hitches_diff,
            Some(TopHitchesDiff {
                count_a: 3,
                count_b: 1,
                count_delta: -2,
                worst_ms_a: Some(142.5),
                worst_ms_b: Some(68.0),
                worst_ms_delta: Some(-74.5),
                worst_t_s_a: Some(12.4),
                worst_t_s_b: Some(5.2),
            })
        );
        assert!(diff.verdict.contains(&"top_hitches count -2 (improved)".to_string()));
        assert!(diff.verdict.contains(&"worst_hitch_ms -74.5 ms (improved)".to_string()));

        let md = format_diff_markdown(&diff);
        assert!(md.contains("## Top Hitches"));
        assert!(md.contains("| top_hitches_count | 3 | 1 | -2 |"));
        assert!(md.contains("| worst_spike_ms | 142.5 (t=12.4s) | 68.0 (t=5.2s) | -74.5 |"));
        assert!(md.contains("_No overlapping metrics between A and B._"));

        // Verify one-sided top_hitches regression (0 -> 1 spike)
        let mut empty = make_base_summary("empty_hitch");
        empty.metrics.clear();
        let reg = build_diff(&empty, &b, "clean.vmon", "spiky.vmon");
        assert!(reg.verdict.contains(&"top_hitches count +1 (regressed)".to_string()));
        assert!(reg.verdict.contains(&"worst_hitch_ms 68.0 ms (regressed)".to_string()));
    }

    #[test]
    fn format_diff_markdown_renders_tables_and_verdict() {
        let mut a = make_base_summary("a3");
        a.duration_s = 30.0;
        a.samples = 300;
        a.fps = Some(FpsSessionSummary {
            fps_avg: 60.0,
            fps_med: 60.0,
            fps_p10: 54.0,
            fps_1pct_low: 50.0,
            fps_0_1pct_low: 45.0,
            frametime_ms_p99: 20.0,
            hitches_50ms: 1,
            hitches_100ms: 0,
            ..Default::default()
        });
        a.metrics.clear();
        a.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats { min: 4000.0, p10: 4100.0, med: 4500.0, avg: 4450.0, p90: 4600.0, max: 4700.0 },
        );

        let mut b = make_base_summary("b3");
        b.duration_s = 30.0;
        b.samples = 300;
        b.fps = Some(FpsSessionSummary {
            fps_avg: 66.0,
            fps_med: 66.0,
            fps_p10: 60.0,
            fps_1pct_low: 56.2,
            fps_0_1pct_low: 50.0,
            frametime_ms_p99: 17.0,
            hitches_50ms: 0,
            hitches_100ms: 2,
            ..Default::default()
        });
        b.metrics.clear();
        b.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats { min: 3800.0, p10: 3900.0, med: 4085.0, avg: 4080.0, p90: 4150.0, max: 4200.0 },
        );

        let diff = build_diff(&a, &b, "run_a.vmon", "run_b.vmon");
        let md = format_diff_markdown(&diff);

        assert!(md.contains("# IVmon A/B Diff: `run_a.vmon` vs `run_b.vmon`"));
        assert!(md.contains("- **A (`run_a.vmon`)**: 30.0s (300 samples)"));
        assert!(md.contains("## Verdict"));
        assert!(md.contains("- fps_1pct_low +12.4% (improved)"));
        assert!(md.contains("- card_used_mb med -415.0 MB (improved)"));
        assert!(md.contains("## FPS & Frametime"));
        assert!(md.contains("| Metric | run_a.vmon | run_b.vmon | Delta | Change |"));
        assert!(md.contains("| fps_1pct_low | 50.0 | 56.2 | +6.2 | +12.4% |"));
        assert!(md.contains("| hitches_100ms | 0 | 2 | +2 | - |"));
        assert!(md.contains("## Metrics"));
        assert!(md.contains("| card_used_mb | 4500.0 | 4085.0 | -415.0 | -9.2% | 4600.0 | 4150.0 | -450.0 | 4700.0 | 4200.0 | -500.0 |"));
    }

    #[test]
    fn build_diff_compares_hitch_clusters_and_renders_markdown() {
        use crate::storage::analyze::{HitchCluster, HitchSummary};

        let mut a = make_base_summary("a_hc");
        a.metrics.clear();
        a.hitch_summary = Some(HitchSummary {
            hitch_ticks_50ms: 8,
            hitch_ticks_100ms: 3,
            cluster_count: 3,
            top_clusters: vec![HitchCluster {
                start_s: 1.0,
                end_s: 1.4,
                duration_s: 0.4,
                ticks: 4,
                peak_ms: 140.0,
                avg_fps: 25.0,
                gpu_util_min: 15,
                gpu_util_max: 20,
            }],
        });

        let mut b = make_base_summary("b_hc");
        b.metrics.clear();
        b.hitch_summary = Some(HitchSummary {
            hitch_ticks_50ms: 2,
            hitch_ticks_100ms: 0,
            cluster_count: 1,
            top_clusters: vec![HitchCluster {
                start_s: 4.0,
                end_s: 4.1,
                duration_s: 0.1,
                ticks: 2,
                peak_ms: 62.0,
                avg_fps: 45.0,
                gpu_util_min: 90,
                gpu_util_max: 95,
            }],
        });

        let diff = build_diff(&a, &b, "a|old.vmon", "b|new.vmon");
        assert_eq!(
            diff.hitch_clusters_diff,
            Some(HitchClustersDiff {
                cluster_count_a: 3,
                cluster_count_b: 1,
                cluster_count_delta: -2,
                hitch_ticks_50ms_a: 8,
                hitch_ticks_50ms_b: 2,
                hitch_ticks_50ms_delta: -6,
                hitch_ticks_100ms_a: 3,
                hitch_ticks_100ms_b: 0,
                hitch_ticks_100ms_delta: -3,
            })
        );
        assert!(diff.verdict.contains(&"hitch_clusters -2 (improved)".to_string()));

        let md = format_diff_markdown(&diff);
        assert!(md.contains("# IVmon A/B Diff: `a/old.vmon` vs `b/new.vmon`"));
        assert!(md.contains("## Hitch Clusters"));
        assert!(md.contains("| cluster_count | 3 | 1 | -2 |"));
        assert!(md.contains("| hitch_ticks_50ms | 8 | 2 | -6 |"));
        assert!(md.contains("| hitch_ticks_100ms | 3 | 0 | -3 |"));
    }

    #[test]
    fn build_diff_filters_subthreshold_noise_without_false_regressions() {
        let mut a = make_base_summary("a_noise");
        a.fps = Some(FpsSessionSummary {
            fps_avg: 240.0,
            fps_med: 240.0,
            fps_p10: 220.0,
            fps_1pct_low: 200.0,
            fps_0_1pct_low: 180.0,
            frametime_ms_p99: 5.0,
            hitches_50ms: 0,
            hitches_100ms: 0,
            ..Default::default()
        });
        a.metrics.clear();
        // Small baseline with huge relative pct but negligible abs delta
        a.metrics.insert(
            "target_cpu_pct".to_string(),
            MetricStats { min: 0.1, p10: 0.1, med: 0.1, avg: 0.1, p90: 0.2, max: 0.3 },
        );
        // Large baseline with >= min_abs delta (35 MB) but tiny relative pct (0.4%)
        a.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats { min: 8000.0, p10: 8000.0, med: 8000.0, avg: 8000.0, p90: 8050.0, max: 8100.0 },
        );
        // Temp: 40C -> 42C (+5.0% pct, +2.0C < 3.0C min_abs)
        a.metrics.insert(
            "temp_c".to_string(),
            MetricStats { min: 40.0, p10: 40.0, med: 40.0, avg: 40.0, p90: 41.0, max: 42.0 },
        );

        let mut b = make_base_summary("b_noise");
        b.fps = Some(FpsSessionSummary {
            fps_avg: 241.5, // +1.5 fps abs, +0.6% < 2.0%
            fps_med: 241.2,
            fps_p10: 221.0,
            fps_1pct_low: 201.0,
            fps_0_1pct_low: 180.5,
            frametime_ms_p99: 5.1, // +2.0%, +0.1ms < 1.0ms
            hitches_50ms: 0,
            hitches_100ms: 0,
            ..Default::default()
        });
        b.metrics.clear();
        b.metrics.insert(
            "target_cpu_pct".to_string(),
            MetricStats { min: 0.1, p10: 0.1, med: 0.2, avg: 0.2, p90: 0.3, max: 0.4 },
        );
        b.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats { min: 8000.0, p10: 8000.0, med: 8035.0, avg: 8035.0, p90: 8060.0, max: 8110.0 },
        );
        b.metrics.insert(
            "temp_c".to_string(),
            MetricStats { min: 40.0, p10: 40.0, med: 42.0, avg: 42.0, p90: 42.0, max: 43.0 },
        );

        let diff = build_diff(&a, &b, "run_a.vmon", "run_b.vmon");
        assert_eq!(diff.verdict, vec!["no significant change".to_string()]);
    }

    #[test]
    fn build_diff_handles_empty_single_sample_and_nan_safe_json() {
        let mut zero_a = make_base_summary("zero_a");
        zero_a.samples = 0;
        zero_a.duration_s = 0.0;
        zero_a.metrics.clear();

        let mut one_b = make_base_summary("one_b");
        one_b.samples = 1;
        one_b.duration_s = 0.0;
        one_b.metrics.insert(
            "card_used_mb".to_string(),
            MetricStats { min: 0.0, p10: 0.0, med: 0.0, avg: 0.0, p90: 0.0, max: 0.0 },
        );

        let diff = build_diff(&zero_a, &one_b, "empty.vmon", "one.vmon");
        let json = serde_json::to_string_pretty(&diff).unwrap();
        assert!(!json.contains("NaN"));
        assert!(!json.contains("-0.0"));

        // Non-finite input values must sanitize cleanly via round1/pct_change
        assert_eq!(round1(f64::NAN), 0.0);
        assert_eq!(round1(f64::INFINITY), 0.0);
        assert_eq!(pct_change(f64::NAN, 10.0), None);
    }
}

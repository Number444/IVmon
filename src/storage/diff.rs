use crate::sensors::fps::FpsSessionSummary;
use crate::storage::analyze::{HitchSpike, MetricStats, SummaryReport};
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
    pub metrics_diff: BTreeMap<String, MetricDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only_in_a: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only_in_b: Vec<String>,
    pub verdict: Vec<String>,
}

#[inline]
fn round1(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

#[inline]
fn pct_change(a: f64, b: f64) -> Option<f64> {
    if a.abs() > 1e-9 {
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
    let pct_sig = d.pct.map(|p| p.abs() >= min_pct).unwrap_or(false);
    if !pct_sig && d.delta.abs() < min_abs {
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

    for rule in METRIC_VERDICT_RULES {
        if let Some(m) = metrics_diff.get(rule.key) {
            let pct_sig = m.med_pct.map(|p| p.abs() >= rule.min_pct).unwrap_or(false);
            if m.med_delta.abs() >= rule.min_abs || pct_sig {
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
        let mut parts = Vec::new();
        if !only_in_a.is_empty() {
            parts.push(format!("only_in_a=[{}]", only_in_a.join(", ")));
        }
        if !only_in_b.is_empty() {
            parts.push(format!("only_in_b=[{}]", only_in_b.join(", ")));
        }
        verdict.push(format!("partial channel profile ({})", parts.join("; ")));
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
        metrics_diff,
        only_in_a,
        only_in_b,
        verdict,
    }
}

fn fmt_opt_pct(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format!("{p:+.1}%"),
        None => "-".to_string(),
    }
}

fn fmt_opt_spike(ms: Option<f64>, t_s: Option<f64>) -> String {
    match (ms, t_s) {
        (Some(m), Some(t)) => format!("{m:.1} (t={t:.1}s)"),
        (Some(m), None) => format!("{m:.1}"),
        _ => "-".to_string(),
    }
}

fn fmt_opt_signed(v: Option<f64>) -> String {
    match v {
        Some(d) => format!("{d:+.1}"),
        None => "-".to_string(),
    }
}

fn sanitize_cell(s: &str) -> String {
    s.replace('|', "/")
}

pub fn format_diff_markdown(diff: &DiffReport) -> String {
    let mut out = String::with_capacity(2048);
    let la = sanitize_cell(&diff.label_a);
    let lb = sanitize_cell(&diff.label_b);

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
                fmt_opt_pct(d.pct)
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
                fmt_opt_pct(d.pct)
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
            fmt_opt_spike(th.worst_ms_a, th.worst_t_s_a),
            fmt_opt_spike(th.worst_ms_b, th.worst_t_s_b),
            fmt_opt_signed(th.worst_ms_delta)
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
                fmt_opt_pct(m.med_pct),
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
            let _ = writeln!(out, "- **Only in A (`{la}`)**: {}", diff.only_in_a.join(", "));
        }
        if !diff.only_in_b.is_empty() {
            let _ = writeln!(out, "- **Only in B (`{lb}`)**: {}", diff.only_in_b.join(", "));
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
}

//! Prometheus metrics, served on `METRICS_PORT` for the cluster only: HTTP requests per route from
//! `axum-prometheus`, plus counters for what can wake Neon. Reading them never touches the
//! database, so scraping can't keep it awake.

use std::sync::OnceLock;

use axum::{Router, routing::get};
use axum_prometheus::{
    EndpointLabel, PrometheusMetricLayer, PrometheusMetricLayerBuilder,
    metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle},
    utils::SECONDS_DURATION_BUCKETS,
};
use metrics::{counter, describe_counter, describe_gauge, gauge};

const DB_CHECKOUTS: &str = "twix_db_checkouts_total";
const DB_CONNECTS: &str = "twix_db_connects_total";
const SYNCS: &str = "twix_open_pr_syncs_total";
const PR_SCANS: &str = "twix_pr_scans_started_total";
const IMPORTS: &str = "twix_draft_imports_total";

/// Installs the global recorder once; counters before that are dropped.
fn pair() -> &'static (PrometheusMetricLayer<'static>, PrometheusHandle) {
    static PAIR: OnceLock<(PrometheusMetricLayer<'static>, PrometheusHandle)> = OnceLock::new();
    PAIR.get_or_init(|| {
        // Ours, installed first: the crate's default spawns a task needing a runtime, and its
        // descriptions of the HTTP metrics would go nowhere before a recorder exists.
        let recorder = PrometheusBuilder::new()
            .set_buckets_for_metric(
                Matcher::Suffix("_duration_seconds".into()),
                SECONDS_DURATION_BUCKETS,
            )
            // Fails only for empty buckets, which a constant can't be; no `expect` (clippy).
            .unwrap_or_else(|_| PrometheusBuilder::new())
            .build_recorder();
        let handle = recorder.handle();
        if let Err(e) = metrics::set_global_recorder(recorder) {
            tracing::error!(error = %e, "metrics recorder not installed");
        }
        let pair = PrometheusMetricLayerBuilder::new()
            .with_prefix("twix")
            .with_ignore_patterns(&["/healthz", "/static/{*path}"])
            // Unmatched paths (bots probing URLs) would each become a series.
            .with_endpoint_label_type(EndpointLabel::MatchedPathWithFallbackFn(|_| {
                "unmatched".into()
            }))
            .with_metrics_from_fn(move || handle)
            .build_pair();
        describe_counter!(
            DB_CHECKOUTS,
            "Pool checkouts that reached the database (a successful ping or a new connection)."
        );
        describe_counter!(DB_CONNECTS, "Database connection attempts.");
        describe_counter!(SYNCS, "Open PR syncs by outcome.");
        describe_counter!(PR_SCANS, "PR history scans started.");
        describe_counter!(IMPORTS, "Imports after draft/ changed, by outcome.");
        describe_gauge!("twix_start_time_seconds", "When the process started.");
        // Every series exists from the start, so alerts see zeros instead of nothing.
        for name in [DB_CHECKOUTS, DB_CONNECTS, PR_SCANS] {
            counter!(name).absolute(0);
        }
        for outcome in ["unchanged", "synced", "incomplete", "failed"] {
            counter!(SYNCS, "outcome" => outcome).absolute(0);
        }
        for outcome in ["ok", "failed"] {
            counter!(IMPORTS, "outcome" => outcome).absolute(0);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        gauge!("twix_start_time_seconds").set(now.unwrap_or_default().as_secs_f64());
        pair
    })
}

/// Call first thing, so nothing counted at startup is lost.
pub fn init() {
    pair();
}

/// Records HTTP requests per route.
pub fn layer() -> PrometheusMetricLayer<'static> {
    pair().0.clone()
}

pub fn router() -> Router {
    let handle = pair().1.clone();
    Router::new().route("/metrics", get(move || async move { handle.render() }))
}

/// Request timings pile up until drained, which a scrape does; this bounds them when nobody
/// scrapes. Touches no DB.
pub fn spawn_upkeep() {
    let handle = pair().1.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            handle.run_upkeep();
        }
    });
}

#[cfg(test)]
pub fn render() -> String {
    pair().1.render()
}

pub fn db_checkout() {
    counter!(DB_CHECKOUTS).increment(1);
}

pub fn db_connect() {
    counter!(DB_CONNECTS).increment(1);
}

/// `outcome`: unchanged, synced, incomplete (some PRs failed: the next tick redoes it all) or
/// failed.
pub fn sync(outcome: &'static str) {
    counter!(SYNCS, "outcome" => outcome).increment(1);
}

pub fn pr_scan_started() {
    counter!(PR_SCANS).increment(1);
}

/// A failed import is retried every tick, waking the database each time.
pub fn draft_import(ok: bool) {
    counter!(IMPORTS, "outcome" => if ok { "ok" } else { "failed" }).increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_render_in_prometheus_text_format() {
        init();
        sync("incomplete");
        let text = pair().1.render();
        assert!(
            text.contains("# TYPE twix_db_checkouts_total counter"),
            "{text}"
        );
        assert!(text.contains("twix_open_pr_syncs_total{outcome=\"unchanged\"} "));
        let incomplete = text
            .lines()
            .find_map(|l| l.strip_prefix("twix_open_pr_syncs_total{outcome=\"incomplete\"} "))
            .and_then(|n| n.parse::<u64>().ok());
        assert!(incomplete.is_some_and(|n| n >= 1), "{text}");
    }
}

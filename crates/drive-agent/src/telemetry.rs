//! Where the agent's spans go: stderr always, and an OTLP collector when
//! one is named (`OTEL_EXPORTER_OTLP_ENDPOINT`, or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` for traces alone). Without one,
//! nothing leaves the machine.
//!
//! The jobs that read whole indexes and the fetches are spans, each
//! recording the process's resident memory when it ends (`process.rss_mb`),
//! so a collector shows which of them grows the agent and by how much.

use opentelemetry::trace::TracerProvider as _;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Keeps the exporter flushing; dropped at exit.
pub struct Guard(Option<opentelemetry_sdk::trace::SdkTracerProvider>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = p.shutdown();
        }
    }
}

fn named(var: &str) -> bool {
    std::env::var(var).is_ok_and(|v| !v.trim().is_empty())
}

/// Install the subscriber (once, at start).
pub fn init(service: &str) -> Guard {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "drive=info,drive_node=info,tower_http=warn".into());
    let fmt = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    let provider = (named("OTEL_EXPORTER_OTLP_ENDPOINT")
        || named("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"))
    .then(|| {
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
            .ok()?;
        Some(
            opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(
                    opentelemetry_sdk::Resource::builder()
                        .with_service_name(service.to_string())
                        .build(),
                )
                .build(),
        )
    })
    .flatten();
    let otel = provider
        .as_ref()
        .map(|p| tracing_opentelemetry::layer().with_tracer(p.tracer("drive")));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt)
        .with(otel)
        .init();
    Guard(provider)
}

/// This process's resident memory in MB (Linux; 0 elsewhere).
pub fn rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * 4096 / (1024 * 1024))
}

/// Record the memory on the current span (call at a job's end).
pub fn mark_rss() {
    tracing::Span::current().record("process.rss_mb", rss_mb());
}

/// Records the memory on the current span when the job it was made in
/// ends, however it returns.
pub struct RssOnDrop;

impl Drop for RssOnDrop {
    fn drop(&mut self) {
        mark_rss();
    }
}

/// One warning per threshold per provider process. Reading the existing
/// snapshot's length avoids exporting another copy under memory pressure.
#[derive(Default)]
pub(crate) struct ProviderLimits {
    memory: bool,
    registry: bool,
}

fn peak_bytes(status: &str) -> u64 {
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1024)
}

impl ProviderLimits {
    fn crossed(&mut self, peak: u64, registry: u64) -> (bool, bool) {
        let memory = !self.memory && peak >= 900_000_000;
        let size = !self.registry && registry >= 155 * 1024 * 1024;
        self.memory |= memory;
        self.registry |= size;
        (memory, size)
    }

    pub(crate) fn check(&mut self, snapshot: &std::path::Path) {
        let peak = std::fs::read_to_string("/proc/self/status")
            .map(|status| peak_bytes(&status))
            .unwrap_or(0);
        let size = snapshot.metadata().map_or(0, |m| m.len());
        let (memory, registry) = self.crossed(peak, size);
        if memory || registry {
            let span = tracing::warn_span!(
                "drive.provider.capacity",
                process.peak_rss_bytes = peak,
                registry.snapshot_bytes = size,
                memory_limit_crossed = memory,
                registry_limit_crossed = registry
            );
            let _entered = span.enter();
            tracing::warn!(
                process.peak_rss_bytes = peak,
                registry.snapshot_bytes = size,
                "check the stay-home provider's memory budget"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_limits_are_independent_and_report_once() {
        assert_eq!(peak_bytes("VmRSS: 33 kB\nVmHWM:\t1000 kB\n"), 1_024_000);
        assert_eq!(peak_bytes("VmRSS: 33 kB"), 0);
        let mut limits = ProviderLimits::default();
        let size = 155 * 1024 * 1024;
        assert_eq!(limits.crossed(899_999_999, size - 1), (false, false));
        assert_eq!(limits.crossed(900_000_000, size - 1), (true, false));
        assert_eq!(limits.crossed(910_000_000, size), (false, true));
        assert_eq!(limits.crossed(910_000_000, size + 1), (false, false));
    }
}

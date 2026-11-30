//! Rotating daily file logging (`tracing-appender`) with mandatory secret redaction
//! (`dore-net::RedactingWriter`) and 7-day retention pruning (architecture section 11).

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use dore_net::RedactingWriter;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Number of days of daily log files retained on disk before pruning.
pub const LOG_RETENTION_DAYS: u64 = 7;

/// Prefix for daily rotating log files (`dore.log.YYYY-MM-DD`).
pub const LOG_FILE_PREFIX: &str = "dore.log";

/// Guard keeping the asynchronous log file writer alive until application shutdown.
pub struct LoggingGuard {
    _file_guard: Option<WorkerGuard>,
}

#[derive(Clone)]
struct RedactingMakeWriter<W> {
    inner: W,
}

impl<'a, W> MakeWriter<'a> for RedactingMakeWriter<W>
where
    W: MakeWriter<'a>,
{
    type Writer = RedactingWriter<W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(self.inner.make_writer())
    }
}

/// Initializes structured `tracing` with daily rotating redacted log files in `logs_dir`
/// (plus redacted console output) and prunes log files older than 7 days.
#[must_use]
pub fn init_rotating_logging(logs_dir: &Path) -> LoggingGuard {
    let _ = fs::create_dir_all(logs_dir);
    prune_expired_logs(logs_dir, LOG_RETENTION_DAYS);

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,dore_audio=info,dore_core=info,dore_storage=info"));

    let file_appender = tracing_appender::rolling::daily(logs_dir, LOG_FILE_PREFIX);
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(RedactingMakeWriter {
            inner: non_blocking,
        });

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_writer(RedactingMakeWriter {
            inner: std::io::stderr,
        });

    let init_res = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init();

    if init_res.is_ok() {
        LoggingGuard {
            _file_guard: Some(guard),
        }
    } else {
        LoggingGuard { _file_guard: None }
    }
}

/// Removes log files in `logs_dir` older than `retention_days` (preserving crash reports for inspection).
pub fn prune_expired_logs(logs_dir: &Path, retention_days: u64) -> usize {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(retention_days.saturating_mul(86_400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let Ok(entries) = fs::read_dir(logs_dir) else {
        return 0;
    };

    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(LOG_FILE_PREFIX) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff && fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

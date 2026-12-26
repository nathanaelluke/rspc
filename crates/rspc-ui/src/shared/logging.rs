use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crossbeam::channel::Sender;
use flexi_logger::{FileSpec, FlexiLoggerError, LoggerHandle};

use super::events::Level;
use crate::AppEvent;

const KEEP_LOGS: usize = 20;
const KEEP_LOGS_FOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Every session writes its own file, so old ones have to be cleared away.
fn remove_old_logs(directory: &Path, now: SystemTime) -> std::io::Result<()> {
    let mut logs = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let session = name
            .strip_prefix("ui-")
            .and_then(|name| name.strip_suffix(".log"))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        if session
            && let Ok(metadata) = entry.metadata()
            && metadata.is_file()
        {
            logs.push((metadata.modified()?, entry.path()));
        }
    }
    logs.sort_unstable();
    let excess = (logs.len() + 1).saturating_sub(KEEP_LOGS);
    for (index, (modified, path)) in logs.into_iter().enumerate() {
        let expired = now
            .duration_since(modified)
            .is_ok_and(|age| age > KEEP_LOGS_FOR);
        if index < excess || expired {
            // Another session may be clearing the same files.
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

pub fn init(tx: Sender<AppEvent>) -> Result<LoggerHandle, FlexiLoggerError> {
    let directory = super::paths::log_dir()?;
    let cleanup = remove_old_logs(&directory, SystemTime::now());
    let handle = start(tx, directory)?;
    if let Err(err) = cleanup {
        log::warn!(err:?; "Failed to remove old logs");
    }
    Ok(handle)
}

pub fn init_console() -> Result<LoggerHandle, FlexiLoggerError> {
    flexi_logger::Logger::try_with_env_or_str("warn")?
        .log_to_stderr()
        // status bar is replicated to the normal log file so it is safe to drop
        .add_writer("status_bar", Box::new(NullWriter))
        .format_for_stderr(console_format)
        .set_palette("1;3;15;4;13".to_string())
        .start()
}

fn session_log(directory: PathBuf) -> FileSpec {
    FileSpec::default()
        .directory(directory)
        .basename(format!("ui-{}", std::process::id()))
        .suppress_timestamp()
}

#[cfg(not(debug_assertions))]
fn start(tx: Sender<AppEvent>, directory: PathBuf) -> Result<LoggerHandle, FlexiLoggerError> {
    flexi_logger::Logger::try_with_env_or_str("info")?
        .log_to_file(session_log(directory))
        .add_writer("status_bar", Box::new(StatusBarWriter { tx }))
        .format_for_files(structured_detailed_format)
        .start()
}

/// Debug builds also show the log in the logs pane.
#[cfg(debug_assertions)]
fn start(tx: Sender<AppEvent>, directory: PathBuf) -> Result<LoggerHandle, FlexiLoggerError> {
    flexi_logger::Logger::try_with_env_or_str("debug")?
        .log_to_file_and_writer(
            session_log(directory),
            Box::new(AppEventChannelWriter {
                tx: tx.clone(),
                format_fn: None,
            }),
        )
        .add_writer("status_bar", Box::new(StatusBarWriter { tx }))
        .format_for_writer(structured_detailed_format)
        .format_for_files(structured_detailed_format)
        .start()
}

struct NullWriter;
impl flexi_logger::writers::LogWriter for NullWriter {
    fn write(
        &self,
        _now: &mut flexi_logger::DeferredNow,
        _record: &log::Record,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

struct StatusBarWriter {
    tx: Sender<AppEvent>,
}

#[cfg(debug_assertions)]
struct AppEventChannelWriter {
    tx: Sender<AppEvent>,
    format_fn: Option<flexi_logger::FormatFunction>,
}

impl flexi_logger::writers::LogWriter for StatusBarWriter {
    fn write(
        &self,
        _now: &mut flexi_logger::DeferredNow,
        record: &log::Record,
    ) -> std::io::Result<()> {
        self.tx
            .send(AppEvent::Status(
                record.args().to_string(),
                record.level().into(),
                Duration::from_secs(5),
            ))
            .map_err(std::io::Error::other)
    }

    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(debug_assertions)]
impl flexi_logger::writers::LogWriter for AppEventChannelWriter {
    fn write(
        &self,
        now: &mut flexi_logger::DeferredNow,
        record: &log::Record,
    ) -> std::io::Result<()> {
        let mut buf = Vec::new();
        if let Some(format) = self.format_fn {
            format(&mut buf, now, record)?;
        }

        self.tx
            .send(AppEvent::Log(buf))
            .map_err(std::io::Error::other)
    }

    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn format(&mut self, format: flexi_logger::FormatFunction) {
        self.format_fn = Some(format);
    }
}

impl From<log::Level> for Level {
    fn from(level: log::Level) -> Self {
        match level {
            log::Level::Error => Level::Error,
            log::Level::Warn => Level::Warn,
            log::Level::Info => Level::Info,
            log::Level::Debug => Level::Debug,
            log::Level::Trace => Level::Trace,
        }
    }
}

fn console_format(
    w: &mut dyn std::io::Write,
    _now: &mut flexi_logger::DeferredNow,
    record: &log::Record,
) -> std::io::Result<()> {
    let mut visitor = Visitor::default();
    record
        .key_values()
        .visit(&mut visitor)
        .map_err(std::io::Error::other)?;
    let level = record.level();

    write!(
        w,
        r"{:<5}: {} {}",
        flexi_logger::style(level).paint(level.to_string()),
        record.args(),
        visitor
    )
}

fn structured_detailed_format(
    w: &mut dyn std::io::Write,
    now: &mut flexi_logger::DeferredNow,
    record: &log::Record,
) -> std::io::Result<()> {
    let mut visitor = Visitor::default();
    record
        .key_values()
        .visit(&mut visitor)
        .map_err(std::io::Error::other)?;
    write!(
        w,
        r#"{} {:<5} thread={} {}:{} message="{}" {}"#,
        now.now_utc_owned()
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        record.level().to_string(),
        std::thread::current().name().unwrap_or("<unnamed>"),
        record.file().unwrap_or("<unnamed>"),
        record.line().unwrap_or(0),
        record.args(),
        visitor
    )
}

#[derive(Debug, Default)]
struct Visitor {
    values: Vec<(String, String)>,
}

impl std::fmt::Display for Visitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (key, value) in &self.values {
            write!(f, r#"{key}="{value}" "#)?;
        }
        Ok(())
    }
}

impl<'kvs> log::kv::VisitSource<'kvs> for Visitor {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        self.values.push((key.to_string(), value.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_session_logs_are_removed_and_other_files_stay() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let now = SystemTime::now();
        let hour = Duration::from_secs(3600);
        let write = |name: &str, age: Duration| {
            let path = dir.path().join(name);
            std::fs::write(&path, "log").expect("write log");
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(now - age))
                .expect("set age");
        };
        for index in 0..30 {
            write(&format!("ui-{index}.log"), hour * index);
        }
        write("ui-99.log", KEEP_LOGS_FOR + hour);
        write("ui-notes.log", KEEP_LOGS_FOR + hour);
        write("other.txt", KEEP_LOGS_FOR + hour);
        remove_old_logs(dir.path(), now).expect("clean up");
        let exists = |name: &str| dir.path().join(name).exists();
        // One slot is left for the session that is starting.
        assert!((0..19).all(|index| exists(&format!("ui-{index}.log"))));
        assert!((19..30).all(|index| !exists(&format!("ui-{index}.log"))));
        assert!(!exists("ui-99.log"));
        assert!(exists("ui-notes.log") && exists("other.txt"));
    }
}

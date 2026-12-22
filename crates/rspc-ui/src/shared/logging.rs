use std::{
    path::Path,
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
    let _ = remove_old_logs(&super::paths::log_dir()?, SystemTime::now());
    #[cfg(debug_assertions)]
    return init_debug(tx);
    #[cfg(not(debug_assertions))]
    return init_release(tx);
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

#[allow(dead_code)]
fn init_release(tx: Sender<AppEvent>) -> Result<LoggerHandle, FlexiLoggerError> {
    flexi_logger::Logger::try_with_env_or_str("info")?
        .log_to_file(
            FileSpec::default()
                .directory(super::paths::log_dir()?)
                .basename(format!("ui-{}", std::process::id()))
                .suppress_timestamp(),
        )
        .add_writer("status_bar", Box::new(StatusBarWriter::new(tx)))
        .format_for_files(structured_detailed_format)
        .set_palette("1;3;15;4;13".to_string())
        .start()
}

#[allow(dead_code)]
fn init_debug(tx: Sender<AppEvent>) -> Result<LoggerHandle, FlexiLoggerError> {
    flexi_logger::Logger::try_with_env_or_str("debug")?
        .log_to_file_and_writer(
            FileSpec::default()
                .directory(super::paths::log_dir()?)
                .basename(format!("ui-{}", std::process::id()))
                .suppress_timestamp(),
            Box::new(AppEventChannelWriter::new(tx.clone())),
        )
        .add_writer("status_bar", Box::new(StatusBarWriter::new(tx)))
        .format_for_writer(structured_detailed_format)
        .format_for_files(structured_detailed_format)
        .set_palette("1;3;15;4;13".to_string())
        .start()
}

pub struct NullWriter;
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

pub struct StatusBarWriter {
    tx: Sender<AppEvent>,
}

impl StatusBarWriter {
    pub fn new(tx: Sender<AppEvent>) -> Self {
        Self { tx }
    }
}

pub struct AppEventChannelWriter {
    tx: Sender<AppEvent>,
    format_fn: Option<flexi_logger::FormatFunction>,
}

impl flexi_logger::writers::LogWriter for StatusBarWriter {
    fn write(
        &self,
        _now: &mut flexi_logger::DeferredNow,
        record: &log::Record,
    ) -> std::io::Result<()> {
        match self.tx.send(AppEvent::Status(
            format!("{}", record.args()),
            record.level().into(),
            Duration::from_secs(5),
        )) {
            Ok(v) => Ok(v),
            Err(err) => Err(std::io::Error::other(err)),
        }
    }

    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

impl AppEventChannelWriter {
    pub fn new(tx: Sender<AppEvent>) -> Self {
        Self {
            tx,
            format_fn: None,
        }
    }
}

impl flexi_logger::writers::LogWriter for AppEventChannelWriter {
    fn write(
        &self,
        now: &mut flexi_logger::DeferredNow,
        record: &log::Record,
    ) -> std::io::Result<()> {
        let mut buf = Vec::new();
        (self.format_fn).map(|fun| fun(&mut buf, now, record));

        match self.tx.send(AppEvent::Log(buf)) {
            Ok(v) => Ok(v),
            Err(err) => Err(std::io::Error::other(err)),
        }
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

pub fn console_format(
    w: &mut dyn std::io::Write,
    _now: &mut flexi_logger::DeferredNow,
    record: &log::Record,
) -> anyhow::Result<(), std::io::Error> {
    let mut visitor = Visitor::new();
    match record.key_values().visit(&mut visitor) {
        Ok(()) => {}
        Err(err) => {
            return Err(std::io::Error::other(err));
        }
    }
    let level = record.level();

    write!(
        w,
        r"{:<5}: {} {}",
        flexi_logger::style(level).paint(level.to_string()),
        record.args(),
        visitor
    )
}

pub fn structured_detailed_format(
    w: &mut dyn std::io::Write,
    now: &mut flexi_logger::DeferredNow,
    record: &log::Record,
) -> anyhow::Result<(), std::io::Error> {
    let mut visitor = Visitor::new();
    match record.key_values().visit(&mut visitor) {
        Ok(()) => {}
        Err(err) => {
            return Err(std::io::Error::other(err));
        }
    }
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

#[derive(Debug)]
struct Visitor {
    values: Vec<(String, String)>,
}

impl Visitor {
    fn new() -> Self {
        Self { values: Vec::new() }
    }
}

impl std::fmt::Display for Visitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for ele in &self.values {
            write!(f, r#"{}="{}" "#, ele.0, ele.1)?;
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

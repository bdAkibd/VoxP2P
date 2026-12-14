use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::writer::{MakeWriter, MakeWriterExt};
use tracing_subscriber::prelude::*;

const LOG_PREFIX: &str = "voxp2p";
const LOG_FILES_TO_KEEP: usize = 7;

struct FileLog {
    directory: PathBuf,
    writer: RollingFileAppender,
}

static FILE_LOG: OnceLock<FileLog> = OnceLock::new();
static INIT: Once = Once::new();

pub fn init() {
    INIT.call_once(|| {
        let file = || -> Box<dyn Write> {
            match FILE_LOG.get() {
                Some(log) => Box::new(log.writer.make_writer()),
                None => Box::new(io::sink()),
            }
        };
        let format = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(file.and(io::stderr));
        let filter = Targets::new()
            .with_default(tracing::Level::WARN)
            .with_target("voxp2p_lib", tracing::Level::INFO);
        if let Err(error) = tracing_subscriber::registry()
            .with(format.with_filter(filter))
            .try_init()
        {
            let _ = writeln!(io::stderr(), "VoxP2P could not initialize logging: {error}");
        }

        std::panic::set_hook(Box::new(|info| {
            tracing::error!(
                panic = %info,
                backtrace = %std::backtrace::Backtrace::force_capture(),
                "Rust panic"
            );
        }));
    });
}

pub fn init_file(app_data_dir: &Path) {
    if FILE_LOG.get().is_some() {
        return;
    }
    let directory = app_data_dir.join("logs");
    match rotating_writer(&directory) {
        Ok(writer) => {
            let _ = FILE_LOG.set(FileLog { directory, writer });
        }
        Err(error) => {
            tracing::warn!(%error, logs = %directory.display(), "Could not open the application log")
        }
    }
}

fn rotating_writer(
    directory: &Path,
) -> Result<RollingFileAppender, tracing_appender::rolling::InitError> {
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_PREFIX)
        .filename_suffix("log")
        .max_log_files(LOG_FILES_TO_KEEP)
        .build(directory)
}

pub fn startup_error_message(error: &dyn std::fmt::Display) -> String {
    tracing::error!(%error, "VoxP2P could not start");
    match FILE_LOG.get() {
        Some(log) => format!("{error}\n\nLogs: {}", log.directory.display()),
        None => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_log_retires_old_logs_and_keeps_unrelated_files() {
        let directory = tempfile::tempdir().unwrap();
        for day in 1..=LOG_FILES_TO_KEEP + 2 {
            let old = directory
                .path()
                .join(format!("voxp2p.2001-01-{day:02}.log"));
            std::fs::write(old, "old log").unwrap();
        }
        let unrelated = directory.path().join("unrelated.log");
        std::fs::write(&unrelated, "keep").unwrap();

        let mut writer = rotating_writer(directory.path()).unwrap();
        writeln!(writer, "startup failure").unwrap();
        writer.flush().unwrap();

        let logs = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("voxp2p.")
            })
            .collect::<Vec<_>>();
        // The appender uses creation timestamps where supported. Files created
        // together can tie, so their names do not determine which are pruned.
        assert_eq!(logs.len(), LOG_FILES_TO_KEEP);
        assert!(logs.iter().any(|path| {
            std::fs::read_to_string(path)
                .unwrap()
                .contains("startup failure")
        }));
        assert_eq!(std::fs::read_to_string(unrelated).unwrap(), "keep");
    }

    #[test]
    fn invalid_log_directory_returns_an_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(rotating_writer(file.path()).is_err());
    }
}

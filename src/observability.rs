use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use parking_lot::Mutex;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

/// Size cap for one daemon log file, and the number of rotated backups kept.
/// 1 MiB per file, 3 backups: daemon.log plus daemon.log.1..3, at most ~4 MiB.
pub(crate) const DAEMON_LOG_MAX_BYTES: u64 = 1024 * 1024;
pub(crate) const DAEMON_LOG_ROTATIONS: usize = 3;

static DAEMON_LOG: OnceLock<Arc<RotatingLog>> = OnceLock::new();

/// Small size-capped rotating log shared by the daemon's tracing layer and its
/// panic hook. Every write redacts registered secrets (the daemon auth token)
/// before touching the file. Panic and error text is otherwise written as is,
/// so on Unix only the owner can read the file.
pub(crate) struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    rotations: usize,
    file: Mutex<Option<File>>,
    secrets: Mutex<Vec<Vec<u8>>>,
}

impl RotatingLog {
    pub(crate) fn open(path: PathBuf, max_bytes: u64, rotations: usize) -> io::Result<Arc<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = open_for_append(&path)?;
        Ok(Arc::new(Self {
            path,
            max_bytes: max_bytes.max(1),
            rotations,
            file: Mutex::new(Some(file)),
            secrets: Mutex::new(Vec::new()),
        }))
    }

    pub(crate) fn register_secret(&self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        let bytes = secret.as_bytes().to_vec();
        let mut secrets = self.secrets.lock();
        if !secrets.iter().any(|known| known == &bytes) {
            secrets.push(bytes);
        }
    }

    pub(crate) fn write_line(&self, line: &str) -> io::Result<()> {
        self.write_bytes(line.as_bytes())
    }

    fn write_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        let mut data = self.redact(bytes);
        let cap = self.max_bytes.min(usize::MAX as u64) as usize;
        if data.len() > cap {
            data.truncate(cap);
        }
        if data.is_empty() {
            return Ok(());
        }
        let mut slot = self.file.lock();
        let mut file = match slot.take() {
            Some(file) => file,
            None => open_for_append(&self.path)?,
        };
        if file.metadata()?.len().saturating_add(data.len() as u64) > self.max_bytes {
            // Windows cannot rename a file while a handle is open.
            drop(file);
            self.rotate();
            // Rotation can stay blocked for as long as another program holds the
            // log. Past the space all files may use together, start over.
            let limit = self.max_bytes.saturating_mul(self.rotations as u64 + 1);
            if std::fs::metadata(&self.path)
                .is_ok_and(|log| log.len().saturating_add(data.len() as u64) > limit)
            {
                let _ = File::create(&self.path);
            }
            file = open_for_append(&self.path)?;
        }
        slot.insert(file).write_all(&data)
    }

    fn redact(&self, bytes: &[u8]) -> Vec<u8> {
        let secrets = self.secrets.lock().clone();
        let mut data = bytes.to_vec();
        for secret in secrets {
            data = replace_all(&data, &secret, b"[REDACTED]");
        }
        data
    }

    /// Set the current file aside before touching a backup. While another
    /// program holds the log open that first rename fails, nothing moves, and
    /// the daemon keeps appending until a later write can rotate.
    fn rotate(&self) {
        let aside = rotated_path(&self.path, 0);
        if aside.exists() {
            // An older file was held open last time, so this segment still waits.
            self.shift_backups();
        }
        if !aside.exists() && std::fs::rename(&self.path, &aside).is_ok() {
            self.shift_backups();
        }
    }

    fn shift_backups(&self) {
        for index in (0..self.rotations).rev() {
            let _ = std::fs::rename(
                rotated_path(&self.path, index),
                rotated_path(&self.path, index + 1),
            );
        }
    }
}

fn open_for_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn replace_all(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut index = 0;
    while index < haystack.len() {
        if haystack[index..].starts_with(needle) {
            out.extend_from_slice(replacement);
            index += needle.len();
        } else {
            out.push(haystack[index]);
            index += 1;
        }
    }
    out
}

#[derive(Clone)]
struct DaemonLogWriter {
    log: Arc<RotatingLog>,
    buffer: Vec<u8>,
}

impl DaemonLogWriter {
    fn new(log: Arc<RotatingLog>) -> Self {
        Self {
            log,
            buffer: Vec::new(),
        }
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.buffer);
        self.log.write_bytes(&data)
    }
}

impl Write for DaemonLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }
}

impl Drop for DaemonLogWriter {
    fn drop(&mut self) {
        let _ = self.flush_buffer();
    }
}

impl<'a> fmt::MakeWriter<'a> for DaemonLogWriter {
    type Writer = DaemonLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DaemonLogWriter::new(Arc::clone(&self.log))
    }
}

pub fn init_tracing() -> Result<()> {
    init_tracing_with_daemon_log(None)
}

/// Initialize daemon tracing with the daemon log file layer (when available)
/// and install the panic hook that records panics in the same rotating log.
pub(crate) fn init_daemon_tracing(log: Option<Arc<RotatingLog>>) -> Result<()> {
    if let Some(log) = log {
        let _ = DAEMON_LOG.set(Arc::clone(&log));
        install_daemon_panic_hook(Arc::clone(&log));
        init_tracing_with_daemon_log(Some(DaemonLogWriter::new(log)))
    } else {
        init_tracing_with_daemon_log(None)
    }
}

fn init_tracing_with_daemon_log(file_writer: Option<DaemonLogWriter>) -> Result<()> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let fmt_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true);
    let file_layer = file_writer.map(|writer| {
        fmt::layer()
            .with_writer(writer)
            .with_ansi(false)
            .with_target(true)
            .with_thread_ids(true)
    });

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(file_layer)
        .try_init()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    tracing::info!(
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        "symforge tracing initialized"
    );

    Ok(())
}

pub(crate) fn register_daemon_log_secret(secret: &str) {
    if let Some(log) = DAEMON_LOG.get() {
        log.register_secret(secret);
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

/// Lifecycle lines (start/shutdown) must survive RUST_LOG=error, so they are
/// written to the rotating file directly instead of through the global filter.
pub(crate) fn write_daemon_lifecycle(line: &str) {
    if let Some(log) = DAEMON_LOG.get() {
        let _ = log.write_line(&format!(
            "{} [{}] {line}\n",
            now_millis(),
            std::process::id()
        ));
    } else {
        tracing::info!("{line}");
    }
}

fn install_daemon_panic_hook(log: Arc<RotatingLog>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|place| format!("{}:{}:{}", place.file(), place.line(), place.column()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let message = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_owned()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "<non-string panic payload>".to_owned()
        };
        let message = message.replace(['\n', '\r'], " ");
        let millis = now_millis();
        let pid = std::process::id();
        let _ = log.write_line(&format!(
            "{millis} [{pid}] PANIC thread={name} location={location} message={message}\n"
        ));
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_hook_token() -> String {
        ["secret-hook-", "token-", "54321"].concat()
    }

    /// A viewer that holds the log open delays rotation. It must not cost a
    /// line or a backup.
    #[cfg(windows)]
    #[test]
    fn a_log_held_open_by_a_viewer_loses_nothing() {
        use std::os::windows::fs::OpenOptionsExt;

        const SHARE_READ_AND_WRITE: u32 = 0x1 | 0x2;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let log = RotatingLog::open(path.clone(), 16, 3).expect("open log");
        for line in [
            "one-------\n",
            "two-------\n",
            "three-----\n",
            "four------\n",
        ] {
            log.write_line(line).expect("fill");
        }
        let viewer = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ_AND_WRITE)
            .open(&path)
            .expect("viewer");
        for line in ["five------\n", "six-------\n"] {
            log.write_line(line).expect("a held log still takes lines");
        }
        drop(viewer);
        log.write_line("seven-----\n").expect("rotates again");
        let all: String = std::iter::once(path.clone())
            .chain((1..=3).map(|index| rotated_path(&path, index)))
            .map(|file| std::fs::read_to_string(file).unwrap_or_default())
            .collect();
        for line in ["two", "three", "four", "five", "six", "seven"] {
            assert!(all.contains(line), "{line} is lost:\n{all}");
        }
    }

    /// A program that never lets go of the log cannot make it grow for ever.
    #[cfg(windows)]
    #[test]
    fn a_log_that_stays_held_open_stays_bounded() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let log = RotatingLog::open(path.clone(), 16, 3).expect("open log");
        let _tail = OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&path)
            .expect("viewer");
        for index in 0..50 {
            log.write_line(&format!("line-{index:04}\n"))
                .expect("write");
            let size = std::fs::metadata(&path).expect("size").len();
            assert!(size <= 16 * 4, "line {index}: {size} bytes");
        }
        let kept = std::fs::read_to_string(&path).expect("read log");
        assert!(kept.ends_with("line-0049\n"), "{kept}");
    }

    /// A viewer on an older file must not cost the segment that rotates next.
    #[cfg(windows)]
    #[test]
    fn a_held_older_log_does_not_lose_the_next_segment() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let log = RotatingLog::open(path.clone(), 16, 3).expect("open log");
        for line in ["one-------\n", "two-------\n"] {
            log.write_line(line).expect("fill");
        }
        let viewer = OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(rotated_path(&path, 1))
            .expect("viewer");
        for line in ["three-----\n", "four------\n"] {
            log.write_line(line).expect("write");
        }
        drop(viewer);
        log.write_line("five------\n").expect("write");
        let all: String = std::iter::once(path.clone())
            .chain((0..=3).map(|index| rotated_path(&path, index)))
            .map(|file| std::fs::read_to_string(file).unwrap_or_default())
            .collect();
        for line in ["one", "two", "three", "four", "five"] {
            assert!(all.contains(line), "{line} is lost:\n{all}");
        }
    }

    #[test]
    fn a_rotated_log_keeps_lines_another_daemon_appends() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let first = RotatingLog::open(path.clone(), 40, 3).expect("open log");
        first
            .write_line(&format!("{}\n", "a".repeat(20)))
            .expect("fill");
        first
            .write_line(&format!("{}\n", "b".repeat(20)))
            .expect("rotate");
        let second = RotatingLog::open(path.clone(), 4096, 3).expect("second daemon");
        second.write_line("second\n").expect("second line");
        first.write_line("first\n").expect("first line");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read log"),
            format!("{}\nsecond\nfirst\n", "b".repeat(20))
        );
    }

    #[test]
    fn rotating_log_redacts_secrets_and_keeps_panic_lines() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let log = RotatingLog::open(path.clone(), 4096, 3).expect("open log");
        log.register_secret("secret-line-token-12345");
        log.write_line("line with secret-line-token-12345 present\n")
            .expect("write secret line");
        log.write_line("1700000000000 PANIC thread=t location=f:1 message=boom\n")
            .expect("write panic line");
        let contents = std::fs::read_to_string(&path).expect("read log");
        assert!(contents.contains("[REDACTED]"), "{contents}");
        assert!(
            !contents.contains("secret-line-token-12345"),
            "secret must be redacted: {contents}"
        );
        assert!(contents.contains("PANIC"), "{contents}");
    }

    #[test]
    fn installed_panic_hook_writes_a_redacted_panic_line() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.log");
        let log = RotatingLog::open(path.clone(), 4096, 3).expect("open log");
        let fake_token = fake_hook_token();
        log.register_secret(&fake_token);
        install_daemon_panic_hook(Arc::clone(&log));
        let result = std::panic::catch_unwind(|| panic!("hook marker {fake_token}"));
        assert!(result.is_err());
        let contents = std::fs::read_to_string(&path).expect("read log");
        let _ = std::panic::take_hook();
        assert!(contents.contains("PANIC"), "{contents}");
        assert!(contents.contains("hook marker"), "{contents}");
        assert!(
            !contents.contains(&fake_token),
            "secret must be redacted: {contents}"
        );
        assert!(contents.contains("[REDACTED]"), "{contents}");
    }
}

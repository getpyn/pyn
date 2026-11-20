use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tracing::warn;

/// Size-rotated log file owned by the daemon (apps write to a pipe, never to the file directly,
/// so the file can always be rotated — also on Windows).
///
/// `app.log` → `app.log.1` → … → `app.log.<backups>`; the oldest is deleted.
pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    backups: u32,
    file: Option<tokio::fs::File>,
    size: u64,
}

/// One log per project, shared by every instance (old and new overlap during a hot-swap) and its hooks.
pub type SharedLog = Arc<Mutex<RotatingLog>>;

impl RotatingLog {
    pub fn shared(path: PathBuf, max_mb: u64, backups: u32) -> SharedLog {
        Arc::new(Mutex::new(Self { path, max_bytes: max_mb.saturating_mul(1024 * 1024), backups, file: None, size: 0 }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.file.is_none() {
            self.open().await?;
        }
        if self.max_bytes > 0 && self.size > 0 && self.size + data.len() as u64 > self.max_bytes {
            self.rotate().await?;
        }
        let file = self.file.as_mut().expect("opened above");
        file.write_all(data).await?;
        file.flush().await?;
        self.size += data.len() as u64;
        Ok(())
    }

    /// Releases the file handle; the next write reopens it. Every write is already flushed, so
    /// nothing is lost. Used for projects that are not running, so a stopped app holds no open
    /// file (on Windows an open handle also blocks deleting or moving the log).
    pub fn close(&mut self) {
        self.file = None;
    }

    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    /// Writes one line marked as coming from PYN (hook start/finish, lifecycle events).
    pub async fn note(&mut self, text: &str) {
        let line = format!("[pyn] {}\n", text);
        if let Err(e) = self.write(line.as_bytes()).await {
            warn!("Could not write to log {:?}: {}", self.path, e);
        }
    }

    async fn open(&mut self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::OpenOptions::new().create(true).append(true).open(&self.path).await?;
        self.size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }

    async fn rotate(&mut self) -> std::io::Result<()> {
        // Close before renaming: Windows can't rename an open file.
        if let Some(mut file) = self.file.take() {
            let _ = file.flush().await;
        }
        if self.backups == 0 {
            let _ = tokio::fs::remove_file(&self.path).await;
        } else {
            let _ = tokio::fs::remove_file(backup_path(&self.path, self.backups)).await;
            for i in (1..self.backups).rev() {
                let from = backup_path(&self.path, i);
                if tokio::fs::metadata(&from).await.is_ok() {
                    tokio::fs::rename(&from, backup_path(&self.path, i + 1)).await?;
                }
            }
            tokio::fs::rename(&self.path, backup_path(&self.path, 1)).await?;
        }
        self.open().await
    }
}

fn backup_path(path: &Path, index: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}", index));
    PathBuf::from(name)
}

/// Copies a child's stdout/stderr into the log until the pipe closes.
/// It keeps reading even when writing fails (disk full): a reader that stops would block the app
/// on a full pipe, which is worse than losing log lines.
pub async fn pump<R: AsyncRead + Unpin>(mut reader: R, log: SharedLog) {
    let mut buf = vec![0u8; 8192];
    let mut write_failed = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut log = log.lock().await;
                match log.write(&buf[..n]).await {
                    Ok(()) => write_failed = false,
                    Err(e) if !write_failed => {
                        warn!("Could not write to log {:?}: {} (output is being dropped)", log.path(), e);
                        write_failed = true;
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

/// Last `lines` lines of a file, reading at most `max_bytes` from its end (never the whole file).
pub fn tail_lines(path: &Path, lines: usize, max_bytes: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut window = 64 * 1024u64;
    loop {
        let start = len.saturating_sub(window.min(max_bytes));
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity((len - start) as usize);
        file.by_ref().take(len - start).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        let all: Vec<&str> = text.lines().collect();
        // The first line of a window that doesn't start at 0 may be cut in half.
        let usable = if start > 0 { &all[all.len().min(1)..] } else { &all[..] };
        if usable.len() >= lines || start == 0 || window >= max_bytes {
            let from = usable.len().saturating_sub(lines);
            return Ok(usable[from..].join("\n"));
        }
        window = window.saturating_mul(4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_logs_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn rotates_and_keeps_backups() {
        let dir = temp_dir("rotate");
        let path = dir.join("app.log");
        let log = RotatingLog::shared(path.clone(), 1, 2);
        let chunk = vec![b'x'; 600 * 1024];
        for _ in 0..5 {
            log.lock().await.write(&chunk).await.unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= 1024 * 1024);
        assert!(backup_path(&path, 1).exists());
        assert!(backup_path(&path, 2).exists());
        assert!(!backup_path(&path, 3).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn closed_log_reopens_on_the_next_write() {
        let dir = temp_dir("close");
        let path = dir.join("app.log");
        let log = RotatingLog::shared(path.clone(), 10, 1);
        log.lock().await.write(b"a\n").await.unwrap();
        log.lock().await.close();
        assert!(!log.lock().await.is_open());
        log.lock().await.write(b"b\n").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pump_copies_everything() {
        let dir = temp_dir("pump");
        let path = dir.join("app.log");
        let log = RotatingLog::shared(path.clone(), 10, 1);
        pump(&b"hello\nworld\n"[..], log).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\nworld\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_reads_only_the_end() {
        let dir = temp_dir("tail");
        let path = dir.join("app.log");
        let content: String = (1..=50_000).map(|i| format!("line {}\n", i)).collect();
        std::fs::write(&path, content).unwrap();
        assert_eq!(tail_lines(&path, 2, 1 << 20).unwrap(), "line 49999\nline 50000");
        assert_eq!(tail_lines(&path, 3, 1 << 20).unwrap().lines().count(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Minimal static file server behind `pyn serve-static`, used for auto-detected static sites so they
//! need no Python/Node install. Serves GET/HEAD from one directory and never anything outside it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

const MAX_HEADER_BYTES: usize = 16 * 1024;
/// A client must send its request headers within this time (idle and slow-header clients hold a slot).
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// A client that accepts no data for this long is dropped. Per write, not per response, so a large file on a
/// slow link still completes while a client that stopped reading frees its slot quickly.
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// About 10 KiB each (header buffer + copy buffer), so the cap costs little memory.
const MAX_CONNECTIONS: usize = 4096;
const COPY_CHUNK: usize = 8 * 1024;

pub async fn serve(host: &str, port: u16, dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let root = tokio::fs::canonicalize(dir)
        .await
        .map_err(|e| format!("cannot serve {:?}: {}", dir, e))?;
    let listener = TcpListener::bind((host, port)).await?;
    println!("Serving {} on http://{}:{}", root.display(), host, port);
    run(listener, Arc::new(root)).await?;
    Ok(())
}

/// Accept loop; only returns if the connection semaphore is closed (it never is).
async fn run(listener: TcpListener, root: Arc<PathBuf>) -> Result<(), tokio::sync::AcquireError> {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = Arc::clone(&limit).acquire_owned().await?;
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // e.g. out of file descriptors: back off instead of spinning.
                eprintln!("accept failed: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let root = Arc::clone(&root);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle(stream, &root).await {
                // Clients that disconnect mid-response are routine; only unexpected errors are worth a line.
                if !matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) {
                    eprintln!("request failed: {}", e);
                }
            }
        });
    }
}

async fn handle(mut stream: TcpStream, root: &Path) -> std::io::Result<()> {
    let head = match tokio::time::timeout(HEADER_TIMEOUT, read_head(&mut stream)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return respond(&mut stream, "431 Request Header Fields Too Large", "", true).await,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Ok(()), // idle client
    };
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let include_body = match method {
        "GET" => true,
        "HEAD" => false,
        _ => return respond(&mut stream, "405 Method Not Allowed", "Allow: GET, HEAD\r\n", true).await,
    };

    let Some(found) = locate(root, target).await else {
        return respond(&mut stream, "404 Not Found", "", include_body).await;
    };
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        content_type(&found.path),
        found.len
    );
    match send_file(&mut stream, header.as_bytes(), found, include_body).await {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(()), // stalled client: drop the connection
        result => result,
    }
}

/// Writes the header and up to `len` bytes of the already opened file (never more than advertised, even if the
/// file grows meanwhile). Every write must make progress within `WRITE_STALL_TIMEOUT`.
async fn send_file(stream: &mut TcpStream, header: &[u8], found: Found, include_body: bool) -> std::io::Result<()> {
    write_with_deadline(stream, header).await?;
    if include_body {
        let mut file = found.file.take(found.len);
        let mut buffer = vec![0u8; COPY_CHUNK];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            write_with_deadline(stream, &buffer[..n]).await?;
        }
    }
    stream.shutdown().await
}

async fn write_with_deadline(stream: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    match tokio::time::timeout(WRITE_STALL_TIMEOUT, stream.write_all(data)).await {
        Ok(result) => result,
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

/// Request line and headers, or `None` when they exceed `MAX_HEADER_BYTES`.
async fn read_head(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(Some(String::from_utf8_lossy(&buffer[..end]).into_owned()));
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Ok(None);
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

async fn respond(stream: &mut TcpStream, status: &str, extra_headers: &str, include_body: bool) -> std::io::Result<()> {
    let body = status.split_once(' ').map(|(_, text)| text).unwrap_or(status);
    let mut response = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
        status,
        body.len(),
        extra_headers
    );
    if include_body {
        response.push_str(body);
    }
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// An opened file that is allowed to be served.
struct Found {
    file: tokio::fs::File,
    path: PathBuf,
    len: u64,
}

/// The file to serve for `target`. Directories serve their `index.html`. The path is canonicalised and must
/// lie under `root`; the file is then opened and, on Linux, the opened handle itself is checked again, so a
/// folder swapped for a symlink between the check and the open can't make it serve a file from elsewhere.
async fn locate(root: &Path, target: &str) -> Option<Found> {
    let requested = request_path(root, target)?;
    let mut path = tokio::fs::canonicalize(&requested).await.ok()?;
    if !servable(root, &path) {
        return None;
    }
    if tokio::fs::metadata(&path).await.ok()?.is_dir() {
        path = tokio::fs::canonicalize(path.join("index.html")).await.ok()?;
        if !servable(root, &path) {
            return None;
        }
    }
    let file = open_regular(&path).await?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let opened = tokio::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).await.ok()?;
        if !servable(root, &opened) {
            return None;
        }
        path = opened;
    }
    let meta = file.metadata().await.ok()?;
    meta.is_file().then_some(Found { file, path, len: meta.len() })
}

/// Opens without blocking on a FIFO or device someone placed in the site folder (reads of regular files are
/// unaffected by O_NONBLOCK).
async fn open_regular(path: &Path) -> Option<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    options.open(path).await.ok()
}

/// A canonical path is served only when it lies under `root` and none of its components is hidden. Checking
/// the canonical form also catches what the request spelling can hide: symlinks, Windows 8.3 short names
/// (`PYNYAM~1.YAM`) and letter case.
fn servable(root: &Path, canonical: &Path) -> bool {
    let Ok(relative) = canonical.strip_prefix(root) else { return false };
    relative
        .components()
        .enumerate()
        .all(|(i, part)| part.as_os_str().to_str().is_some_and(|s| segment_allowed(s, i == 0)))
}

/// Dotfiles and dot-folders (`.env`, `.git`) and PYN's own project files hold secrets and must never be served.
/// Only a top-level `.well-known` (ACME challenges, security.txt) is allowed. A trailing dot or space is refused
/// too: Windows drops them, so `pyn.yaml.` would open `pyn.yaml`.
fn segment_allowed(segment: &str, top_level: bool) -> bool {
    if segment.starts_with('.') {
        return top_level && segment.eq_ignore_ascii_case(".well-known");
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return false;
    }
    !["pyn.yaml", "pyn.yml"].iter().any(|name| segment.eq_ignore_ascii_case(name))
}

/// Maps a request target to a path under `root`, rejecting anything that could step outside it:
/// `..` (also percent-encoded), backslashes, drive letters / NTFS streams (`:`) and NUL bytes, plus
/// segments that must not be served (see `segment_allowed`).
fn request_path(root: &Path, target: &str) -> Option<PathBuf> {
    let path = target.split(['?', '#']).next()?;
    if !path.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path)?;
    let mut out = root.to_path_buf();
    let mut depth = 0;
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            s if s.contains(['\\', ':', '\0']) => return None,
            s if !segment_allowed(s, depth == 0) => return None,
            s => {
                out.push(s);
                depth += 1;
            }
        }
    }
    Some(out)
}

/// `%XX` decoding; `None` for malformed escapes or a result that isn't UTF-8.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn content_type(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_and_unsafe_segments_are_rejected() {
        let root = Path::new("/srv/site");
        assert_eq!(request_path(root, "/a/b.css?v=1"), Some(root.join("a").join("b.css")));
        assert_eq!(request_path(root, "/"), Some(root.to_path_buf()));
        for bad in ["/../secret", "/a/../../x", "/%2e%2e/secret", "/a%2F..%2F..%2Fx", "/a\\..\\x", "/C:/Windows", "/x%00", "/%zz", "no-slash"] {
            assert_eq!(request_path(root, bad), None, "{} must be rejected", bad);
        }
    }

    #[test]
    fn secrets_and_hidden_files_are_not_served() {
        let root = Path::new("/srv/site");
        for bad in [
            "/.env",
            "/.git/config",
            "/a/.htpasswd",
            "/%2eenv",
            "/pyn.yaml",
            "/PYN.YML",
            "/sub/pyn.yaml",
            "/pyn.yaml.",
            "/pyn.yaml%20",
            "/a/.well-known/x",
        ] {
            assert_eq!(request_path(root, bad), None, "{} must be rejected", bad);
        }
        assert_eq!(
            request_path(root, "/.well-known/acme-challenge/t"),
            Some(root.join(".well-known").join("acme-challenge").join("t"))
        );
        assert!(request_path(root, "/assets/app.v1.js").is_some());

        assert!(servable(root, &root.join("index.html")));
        assert!(!servable(root, &root.join(".git").join("HEAD")), "a symlink resolving into .git");
        assert!(!servable(root, &root.join("pyn.yaml")));
        assert!(!servable(root, Path::new("/srv/other/index.html")));
    }

    #[tokio::test]
    async fn serves_files_index_and_404() {
        let dir = std::env::temp_dir().join(format!("pyn_static_srv_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>home</h1>").unwrap();
        std::fs::write(dir.join("docs").join("index.html"), "docs").unwrap();
        std::fs::write(dir.join("app.js"), "x()").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let root = Arc::new(std::fs::canonicalize(&dir).unwrap());
        let server = tokio::spawn(run(listener, root));

        let get = |request: &'static str| async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        };

        let home = get("GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(home.starts_with("HTTP/1.1 200 OK") && home.ends_with("<h1>home</h1>"), "{}", home);
        assert!(home.contains("text/html"));
        assert!(get("GET /docs/ HTTP/1.1\r\n\r\n").await.ends_with("docs"));
        assert!(get("GET /app.js HTTP/1.1\r\n\r\n").await.contains("text/javascript"));
        let head = get("HEAD /app.js HTTP/1.1\r\n\r\n").await;
        assert!(head.contains("Content-Length: 3") && head.ends_with("\r\n\r\n"), "HEAD has no body");
        assert!(get("GET /missing HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        assert!(get("GET /%2e%2e/%2e%2e/etc/passwd HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        assert!(get("POST / HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 405"));
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join("pyn.yaml"), "cmd: x").unwrap();
        assert!(get("GET /.env HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));
        assert!(get("GET /Pyn.Yaml HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 404"));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! tursodb-search-http: loopback HTTP/1.1 server for the experimental
//! Elasticsearch-compatible frontend (T19 slice 1).
//!
//! Hand-rolled HTTP/1.1 in the style of cli/sync_server.rs:
//! Content-Length only (chunked -> 400), 32 KiB header cap, 16 MiB
//! body cap, one serialized connection. Bind defaults to loopback;
//! TLS/auth beyond an optional bearer token are out of scope.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use turso_core::io::PlatformIO;
use turso_core::{DatabaseOpts, OpenFlags};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut bind = "127.0.0.1:9200".to_string();
    let mut db_path = "es-frontend.db".to_string();
    let mut token_env: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" => bind = args.get(i + 1).cloned().unwrap_or_else(|| usage()),
            "--db" => db_path = args.get(i + 1).cloned().unwrap_or_else(|| usage()),
            "--token-env" => token_env = Some(args.get(i + 1).cloned().unwrap_or_else(|| usage())),
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown argument {other}");
                usage()
            }
        }
        i += 2;
    }
    let token = match &token_env {
        Some(name) => {
            // Fail closed: a requested token that is absent or empty
            // must never silently disable authentication.
            match std::env::var(name) {
                Ok(v) if !v.is_empty() => Some(v),
                _ => {
                    eprintln!(
                        "error: --token-env {name} requested but the variable is                          unset or empty; refusing to start unauthenticated"
                    );
                    std::process::exit(2);
                }
            }
        }
        None => None,
    };
    #[allow(clippy::arc_with_non_send_sync)]
    let io = Arc::new(PlatformIO::new().unwrap());
    let opts = DatabaseOpts::new().with_index_method(true);
    let path_arg: &str = if db_path == ":memory:" {
        ":memory:"
    } else {
        &db_path
    };
    let db = turso_core::Database::open_file_with_flags(
        io,
        path_arg,
        OpenFlags::default(),
        opts,
        None,
        Arc::new(turso_sqlite::SqliteDialect),
    )
    .expect("open database");
    let conn = db
        .connect(turso_core::ConnectOpts::new(
            turso_core::SessionRole::Superuser,
        ))
        .expect("connect");
    let _ = conn.execute("PRAGMA journal_mode = WAL");
    let state = Arc::new(Mutex::new(conn));
    let token = Arc::new(token);
    let listener = TcpListener::bind(&bind).expect("bind");
    eprintln!("tursodb-search-http listening on {bind} (db={db_path})");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let state = state.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let _ = handle_client(stream, &state, &token);
        });
    }
}

fn usage() -> ! {
    eprintln!("usage: tursodb-search-http [--bind 127.0.0.1:9200] [--db PATH] [--token-env VAR]");
    std::process::exit(2);
}

fn handle_client(
    mut stream: TcpStream,
    state: &Arc<Mutex<Arc<turso_core::Connection>>>,
    token: &Arc<Option<String>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    // Read headers (cap 32 KiB).
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 32 * 1024 {
            let _ = stream.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return Ok(());
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut content_length: usize = 0;
    let mut chunked = false;
    let mut auth: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = v.parse().unwrap_or(0),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "authorization" => auth = Some(v.to_string()),
                _ => {}
            }
        }
    }
    if chunked {
        let body = r#"{"error":{"type":"illegal_argument_exception","reason":"chunked transfer encoding is not supported"},"status":400}"#;
        return write_response(&mut stream, 400, body);
    }
    if content_length > turso_search_http::MAX_BODY_BYTES {
        let body = r#"{"error":{"type":"illegal_argument_exception","reason":"request body too large"},"status":413}"#;
        return write_response(&mut stream, 413, body);
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    let token_ok = match token.as_ref() {
        None => true,
        Some(expected) => auth
            .as_deref()
            .map(|a| a == format!("Bearer {expected}"))
            .unwrap_or(false),
    };
    // Hold the serialization lock across the whole handler call:
    // dropping it between statements would let concurrent requests
    // interleave multi-statement transactions (review BLOCK).
    let conn = state.lock().unwrap_or_else(|e| e.into_inner());
    let (status, json) = turso_search_http::handle(&conn, &method, &path, &body, token_ok);
    drop(conn);
    write_response(&mut stream, status, &json.to_string())
}

fn write_response(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

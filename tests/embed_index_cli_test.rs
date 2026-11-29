//! #633: with the `remote-embed` feature, `contextsmith index` builds the BM25 index first and
//! then tries to embed. Every embedding outcome is non-fatal: exit 0, index.db stays usable.
#![cfg(feature = "remote-embed")]

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("run git");
    assert!(st.success(), "git {args:?} failed");
}

/// A one-file committed repo.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q"]);
    git(d, &["config", "user.email", "t@example.com"]);
    git(d, &["config", "user.name", "t"]);
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("src/lib.rs"), "pub fn zebrafish() -> u32 { 1 }\n").unwrap();
    git(d, &["add", "src/lib.rs"]);
    git(d, &["commit", "-q", "-m", "init"]);
    tmp
}

/// Run `contextsmith index --repo <dir>` with the embedding env reset, then `envs` applied.
fn index(dir: &Path, envs: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_contextsmith"))
        .args(["index", "--repo", dir.to_str().unwrap()])
        .env_remove("EMBEDDING_SVC_URL")
        .env_remove("EMBEDDING_ALLOW_INSECURE")
        .env_remove("EMBEDDING_API_KEY")
        .envs(envs.iter().copied())
        .output()
        .expect("run contextsmith")
}

/// A file row and a stored embedding exist in `<dir>/.contextsmith/index.db`.
fn db_counts(dir: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open(dir.join(".contextsmith/index.db")).unwrap();
    let count = |t: &str| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
            .unwrap()
    };
    (count("files"), count("embeddings"))
}

#[test]
fn index_skips_embeddings_with_a_note_when_url_unset() {
    let tmp = repo();
    let out = index(tmp.path(), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "exit {:?}: {stderr}",
        out.status.code()
    );
    assert!(stderr.contains("skipping embeddings"), "stderr: {stderr}");
    assert_eq!(db_counts(tmp.path()), (1, 0));
}

#[test]
fn index_warns_but_exits_zero_when_embedding_service_unreachable() {
    let tmp = repo();
    // A port that was free a moment ago: connections are refused.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let url = format!("http://127.0.0.1:{port}");
    let out = index(tmp.path(), &[("EMBEDDING_SVC_URL", &url)]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "exit {:?}: {stderr}",
        out.status.code()
    );
    assert!(
        stderr.contains("warning: embedding generation failed"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("skipping embeddings"), "stderr: {stderr}");
    // The BM25 index is still there and usable; nothing was embedded.
    assert_eq!(db_counts(tmp.path()), (1, 0));
}

#[test]
fn index_warns_but_exits_zero_when_url_is_insecure_remote() {
    let tmp = repo();
    // Refused before any connection is made, so this needs no network.
    let out = index(tmp.path(), &[("EMBEDDING_SVC_URL", "http://example.com")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "exit {:?}: {stderr}",
        out.status.code()
    );
    assert!(
        stderr.contains("embedding generation failed")
            && stderr.contains("EMBEDDING_ALLOW_INSECURE"),
        "stderr: {stderr}"
    );
    assert_eq!(db_counts(tmp.path()), (1, 0));
}

#[test]
fn index_reports_embedded_file_count_when_service_answers() {
    let tmp = repo();
    // One-shot loopback HTTP server answering a single embedding request.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Detached on purpose: if `index` never connects, the test must fail on its assertions
    // instead of hanging in `join`.
    std::thread::spawn(move || {
        let Ok((mut s, _)) = listener.accept() else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = s.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf).to_lowercase();
            if let Some(h) = text.find("\r\n\r\n") {
                let len = text
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= h + 4 + len {
                    break;
                }
            }
        }
        let body = r#"{"vectors": [[1.0, 0.5]]}"#;
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let out = index(tmp.path(), &[("EMBEDDING_SVC_URL", &url)]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "exit {:?}: {stderr}",
        out.status.code()
    );
    assert!(
        stdout.contains("embeddings: 1 files (remote-embed)"),
        "stdout: {stdout}"
    );
    assert_eq!(db_counts(tmp.path()), (1, 1));
}

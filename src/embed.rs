//! Semantic search: dense embeddings + Reciprocal Rank Fusion (RRF) with BM25.
//!
//! The DB-facing logic (vector storage, cosine search, RRF fusion) is always
//! compiled and unit-tested with a mock embedder. Only the concrete network
//! client [`RemoteEmbedder`] is gated behind the `remote-embed` feature so the
//! default crates.io build stays lean and works offline (BM25 only).

use anyhow::Result;
use rusqlite::{params, Connection};

/// Embedding intent. e5-style models embed documents and queries differently;
/// the embedding service applies the right prefix based on this mode, so callers
/// pass raw text (no manual `passage:` / `query:` prefixing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedMode {
    /// Documents being indexed.
    Index,
    /// A search query.
    Search,
}

impl EmbedMode {
    pub fn as_str(self) -> &'static str {
        match self {
            EmbedMode::Index => "index",
            EmbedMode::Search => "search",
        }
    }
}

/// Produces dense vectors for a batch of texts. Implementations may be remote
/// (HTTP embedding service) or, in the future, local (ONNX).
pub trait Embedder {
    /// Embed each input text, returning one vector per input in the same order.
    fn embed(&self, texts: &[String], mode: EmbedMode) -> Result<Vec<Vec<f32>>>;

    /// Identifier of the model behind this embedder. Stored in the index `meta`
    /// table; when it changes, every stored vector is recomputed.
    fn model_id(&self) -> String {
        "unknown".to_string()
    }
}

const EMBED_MODEL_KEY: &str = "embed_model";
const EMBED_DIM_KEY: &str = "embed_dim";

fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    crate::index_builder::IndexDb::get_meta_on(conn, key)
}

/// Serialize a vector as little-endian f32 bytes for BLOB storage.
pub fn vec_to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// Deserialize a little-endian f32 BLOB back into a vector.
pub fn blob_to_vec(b: &[u8]) -> Vec<f32> {
    (0..b.len() / 4)
        .map(|i| f32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]))
        .collect()
}

/// Cosine similarity in [-1, 1]; returns 0.0 if either vector is zero-length
/// or if the lengths differ (a dimension mismatch is never silently truncated).
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

/// Reciprocal Rank Fusion over several ranked lists.
///
/// Each list is ordered best-first; an item's fused score is the sum of
/// `1 / (k + rank)` (rank is 1-based) across the lists it appears in. `k=60` is
/// the standard constant. Returns the top `top_n` file ids by fused score; equal
/// scores are ordered by ascending file id so the result is deterministic.
pub fn rrf_fuse(rankings: &[&[(i64, f32)]], k: f64, top_n: usize) -> Vec<(i64, f32)> {
    use std::collections::HashMap;
    let mut acc: HashMap<i64, f64> = HashMap::new();
    for ranking in rankings {
        for (rank, (fid, _)) in ranking.iter().enumerate() {
            *acc.entry(*fid).or_insert(0.0) += 1.0 / (k + (rank as f64) + 1.0);
        }
    }
    // Sort on the f64 sums with the file id as tie-break: HashMap iteration order is
    // random per run, so without it equal scores (common in RRF) would reorder and
    // the `top_n` cut would change between runs.
    // NaN sums (e.g. a NaN `k`) have no rank, so drop them before the total-order sort.
    let mut fused: Vec<(i64, f64)> = acc.into_iter().filter(|(_, s)| !s.is_nan()).collect();
    fused.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused.truncate(top_n);
    fused.into_iter().map(|(id, s)| (id, s as f32)).collect()
}

/// True if a file's text is empty or whitespace only. Such a file is neither embedded nor
/// used as a seed (#564, #635); `select` classifies seeds with the same test.
pub(crate) fn is_blank_text(content: &str) -> bool {
    content.trim().is_empty()
}

/// Remove the stored vectors of `ids` (files that no longer have anything to embed).
fn delete_vectors_for(conn: &Connection, ids: &[i64]) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Deferred)?;
    for id in ids {
        conn.execute("DELETE FROM embeddings WHERE file_id = ?1", [id])?;
    }
    tx.commit()?;
    Ok(())
}

/// True if the `embeddings` table has at least one stored vector.
pub fn has_embeddings(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))?;
    Ok(n > 0)
}

/// Max characters of file content fed to the embedder (e5 context budget).
const EMBED_CHAR_LIMIT: usize = 8000;
/// Batch size for incremental streaming — files are read and embedded in
/// chunks of this size so peak RSS stays bounded at `EMBED_BATCH × EMBED_CHAR_LIMIT`
/// (≈ 64 × 8 000 chars ≈ 512 KB of text) rather than growing with repo size.
const EMBED_BATCH: usize = 64;

/// Incrementally embed source files whose content SHA has changed and store
/// vectors in the `embeddings` table.
///
/// Only files where `embeddings.content_sha IS NULL OR content_sha != blob_sha`
/// (this includes the `reembed:<sha>` mark that `index --force` writes)
/// are re-embedded; unchanged files are left untouched. The exception is a
/// change of embedder model or vector dimension (recorded in `meta` as
/// `embed_model` / `embed_dim`): all stored vectors are then recomputed. Files are processed in
/// chunks of [`EMBED_BATCH`] to cap peak RAM usage. Returns the number of files
/// actually embedded (skipped files are not counted).
pub fn populate_embeddings(
    repo_root: &std::path::Path,
    embedder: &dyn Embedder,
    db: &crate::index_builder::IndexDb,
) -> Result<usize> {
    let conn = db.connection();
    // BEGIN / INSERT / COMMIT can all hit SQLITE_BUSY when another process
    // holds the write lock; present the same friendly message as `build_index`.
    populate_embeddings_inner(repo_root, embedder, db, false)
        .map_err(|e| crate::index_builder::friendly_lock_error(conn, e))
}

/// Drop every stored vector and record `model` as the one that makes the next
/// ones. Run inside the transaction that writes the first replacement batch.
fn replace_all_vectors_for(conn: &Connection, model: &str) -> Result<()> {
    conn.execute("DELETE FROM embeddings", [])?;
    crate::index_builder::IndexDb::upsert_meta_on(conn, EMBED_MODEL_KEY, model)?;
    Ok(())
}

/// `replace_all`: the stored vectors are to be replaced (they come from another
/// model or dimension). Nothing is deleted until a new batch has been embedded;
/// that batch then replaces all old vectors in one transaction, so a failing
/// embedder leaves the old index (and its model id) untouched (#644).
fn populate_embeddings_inner(
    repo_root: &std::path::Path,
    embedder: &dyn Embedder,
    db: &crate::index_builder::IndexDb,
    replace_all: bool,
) -> Result<usize> {
    let conn = db.connection();
    // Query only the files that actually need (re-)embedding — avoids the
    // full-table DELETE and re-insert of the previous implementation.
    //
    // A different embedding model than the one that produced the stored vectors
    // invalidates all of them, even for files whose content is unchanged.
    let model = embedder.model_id();
    let mut replace_all = replace_all
        || (has_embeddings(conn)?
            && get_meta(conn, EMBED_MODEL_KEY)?.as_deref() != Some(model.as_str()));
    if !replace_all {
        db.upsert_meta(EMBED_MODEL_KEY, &model)?;
    }
    let stale_files = if replace_all {
        db.all_files_for_embed()?
    } else {
        db.files_needing_embed()?
    };
    if stale_files.is_empty() {
        if replace_all {
            // No file left to embed: the old vectors have nothing to be replaced by.
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Deferred,
            )?;
            replace_all_vectors_for(conn, &model)?;
            tx.commit()?;
        }
        return Ok(0);
    }
    // Paths come from index.db, which may be untrusted (e.g. shipped in the
    // repo): only tracked files may be read and sent out (#447, #395).
    let git_repo = crate::GitRepo::new(repo_root)?;
    let git_index = git_repo.open_index()?;

    let mut written = 0usize;
    let mut run_dim: Option<usize> = None;
    // A file that could not be read is not the same as one with nothing to embed.
    let mut any_unreadable = false;

    // Stream through stale files in chunks so we never allocate more than
    // EMBED_BATCH file contents at once.
    for chunk in stale_files.chunks(EMBED_BATCH) {
        // Build (id, sha, text) triples, skipping unreadable files.
        let mut ids: Vec<i64> = Vec::with_capacity(chunk.len());
        let mut shas: Vec<String> = Vec::with_capacity(chunk.len());
        let mut texts: Vec<String> = Vec::with_capacity(chunk.len());
        let mut blank_ids: Vec<i64> = Vec::new();

        for (id, rel, _) in chunk {
            let abs_path = repo_root.join(rel);
            let content = match git_repo.read_indexed(&git_index, std::path::Path::new(rel)) {
                Ok(s) => s,
                Err(e) => {
                    crate::path_kind::warn(&format!("warn: skip {:?}: {e}", abs_path));
                    any_unreadable = true;
                    continue;
                }
            };
            // Nothing to embed (and a service may refuse empty text): skip it (#635).
            if is_blank_text(&content) {
                blank_ids.push(*id);
                continue;
            }
            // Stamp the vector with the hash of the text just read (the same blob hash the
            // scan stores as `blob_sha`), not the `blob_sha` from index.db: the file may have
            // changed since the scan. A later change then shows as `content_sha != blob_sha`,
            // so the vector is not ranked and the file is embedded again (#644).
            let sha = git2::Oid::hash_object(git2::ObjectType::Blob, content.as_bytes())?;
            let truncated: String = content.chars().take(EMBED_CHAR_LIMIT).collect();
            ids.push(*id);
            shas.push(sha.to_string());
            texts.push(truncated);
        }

        // A vector of an earlier, non-blank version is of no use now. While the whole
        // set is still to be replaced (`replace_all`) the first new batch removes it.
        if !replace_all && !blank_ids.is_empty() {
            delete_vectors_for(conn, &blank_ids)?;
        }

        if ids.is_empty() {
            continue;
        }

        // Embed this batch.
        let vecs = embedder.embed(&texts, EmbedMode::Index)?;
        if vecs.len() != texts.len() {
            anyhow::bail!(
                "embedder returned {} vectors for {} texts",
                vecs.len(),
                texts.len()
            );
        }

        // A different vector dimension than the stored one means the existing
        // vectors are unusable: drop them and start over with the new dimension.
        let dim = vecs.first().map_or(0, |v| v.len());
        if vecs.iter().any(|v| v.len() != dim) {
            anyhow::bail!("embedder returned vectors of differing dimensions within one batch");
        }
        match run_dim {
            Some(d) if d != dim => anyhow::bail!(
                "embedding dimension changed mid-run ({d} -> {dim}); \
                 re-run to rebuild embeddings"
            ),
            _ => run_dim = Some(dim),
        }
        let stored_dim = get_meta(conn, EMBED_DIM_KEY)?;
        if written == 0
            && !replace_all
            && stored_dim.as_deref() != Some(dim.to_string().as_str())
            && has_embeddings(conn)?
        {
            // Start over with every file; the old vectors go with the first batch.
            return populate_embeddings_inner(repo_root, embedder, db, true);
        }

        // Persist each vector with its content_sha in a single transaction.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Deferred)?;
        // An early `?` return drops `tx`, which rolls back.
        if replace_all {
            replace_all_vectors_for(conn, &model)?;
        }
        crate::index_builder::IndexDb::upsert_meta_on(conn, EMBED_DIM_KEY, &dim.to_string())?;
        for ((id, sha), v) in ids.iter().zip(shas.iter()).zip(vecs.iter()) {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector, content_sha)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(file_id) DO UPDATE
                   SET vector      = excluded.vector,
                       content_sha = excluded.content_sha",
                params![id, vec_to_blob(v), sha],
            )?;
        }
        tx.commit()?;
        replace_all = false;
        written += ids.len();
    }

    // Still `replace_all` here: every file was blank (or unreadable), so no batch ever
    // replaced the old vectors. With only blank files nothing is left to embed, so they go
    // like in the empty-list case above; after a read failure they are kept (#635).
    if replace_all && !any_unreadable {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Deferred)?;
        replace_all_vectors_for(conn, &model)?;
        tx.commit()?;
    }

    Ok(written)
}

/// Cosine-rank stored file vectors against a query vector, best-first.
///
/// Streams rows from the DB one at a time and keeps only a `(file_id, score)` pair per row,
/// so the full `embeddings` table (~3 KiB per vector at 768 dims) is never loaded into RAM.
///
/// Vectors made from an older version of the file (`content_sha` differs from
/// `files.blob_sha`) are not ranked.
///
/// **Upper bound**: `top_n` is capped internally at `SEARCH_VECTORS_MAX` so
/// callers cannot accidentally request unbounded results. Use
/// `fuse_seeds`, which sets `top_n * 3`, for higher-recall RRF pre-filtering.
pub fn search_vectors(conn: &Connection, query: &[f32], top_n: usize) -> Result<Vec<(i64, f32)>> {
    // Cap `top_n` to prevent pathologically large results.
    let effective_n = top_n.min(SEARCH_VECTORS_MAX);
    let mut scored: Vec<(i64, f32)> = Vec::new();

    // A vector whose `content_sha` differs from the file's current `blob_sha`
    // was made from older text: leave it out until the next embed replaces it
    // (#617). `--force` marks vectors `reembed:<sha>`: still usable while the file
    // is unchanged (`sha` = `blob_sha`), left out once it is edited (#644). A NULL
    // `content_sha` (a row from an older DB) or a missing `files` row is not judged.
    let mut stmt = conn.prepare(
        "SELECT e.file_id, e.vector
         FROM embeddings e LEFT JOIN files f ON f.id = e.file_id
         WHERE e.content_sha IS NULL OR f.id IS NULL OR e.content_sha = f.blob_sha
            OR e.content_sha = 'reembed:' || f.blob_sha",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let fid: i64 = row.get(0)?;
        let blob: Vec<u8> = row.get(1)?;
        // Skip rows whose dimension differs from the query (stale/malformed
        // vectors) rather than ranking them with a meaningless score.
        if !blob.len().is_multiple_of(4) || blob.len() / 4 != query.len() {
            continue;
        }
        let score = cosine(query, &blob_to_vec(&blob));
        // A NaN score has no rank and would break the total order that `sort_by` relies on; skip it.
        if score.is_nan() {
            continue;
        }
        scored.push((fid, score));
    }

    // Best first; ties go to the lower file_id.
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(effective_n);
    Ok(scored)
}

/// Maximum number of results `search_vectors` will return.
///
/// This caps the number of results returned, so callers cannot request unbounded top-k
/// output; it does not bound memory while ranking. Every scored row is collected as a
/// 16-byte `(i64, f32)` pair before the sort, so 1 M stored vectors need about 16 MB.
/// 3 000 results still give RRF plenty of candidates to fuse.
const SEARCH_VECTORS_MAX: usize = 3_000;

/// Generate embeddings for the indexed files via the remote embedding service.
///
/// Returns `None` when `EMBEDDING_SVC_URL` is not configured (nothing was
/// attempted), `Some(Err)` when the configuration is refused (plain `http://` to
/// a non-loopback host without `EMBEDDING_ALLOW_INSECURE=1`), otherwise the number of files embedded or the failure.
#[cfg(feature = "remote-embed")]
pub fn embed_index(
    repo: &crate::GitRepo,
    db: &crate::index_builder::IndexDb,
) -> Option<Result<usize>> {
    let embedder = match RemoteEmbedder::from_env() {
        Ok(Some(e)) => e,
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    Some(populate_embeddings(repo.root(), &embedder, db))
}

/// Fuse BM25 seeds with vector-search seeds via RRF.
///
/// Embeds the task (prefixed `query: ` for e5), ranks stored vectors, and RRF-
/// fuses that ranking with `bm25`. If no embeddings are stored, returns the
/// BM25 seeds unchanged so the caller stays backward compatible.
#[cfg(test)]
pub fn fuse_seeds(
    conn: &Connection,
    embedder: &dyn Embedder,
    task: &str,
    bm25: &[(i64, f32)],
    top_n: usize,
) -> Result<Vec<(i64, f32)>> {
    fuse_seeds_with_status(conn, embedder, task, bm25, top_n, &|_| true).map(|(seeds, _)| seeds)
}

/// True if any component is NaN or infinite.
fn has_non_finite(v: &[f32]) -> bool {
    v.iter().any(|x| !x.is_finite())
}

/// Like [`fuse_seeds`], but also reports whether vector fusion actually ran
/// (`true`) or the BM25 seeds were returned unchanged (`false`: no stored
/// embeddings, empty query vector, or dimension mismatch / mixed dimensions).
///
/// `usable` says whether a file id may become a vector seed (readable and non-blank, #564);
/// ids it rejects are dropped from the vector ranking before fusion. `bm25` is taken as is.
pub fn fuse_seeds_with_status(
    conn: &Connection,
    embedder: &dyn Embedder,
    task: &str,
    bm25: &[(i64, f32)],
    top_n: usize,
    usable: &dyn Fn(i64) -> bool,
) -> Result<(Vec<(i64, f32)>, bool)> {
    if !has_embeddings(conn)? {
        return Ok((bm25.to_vec(), false));
    }
    // Same dimension but a different model means a different vector space; the
    // stored id is absent in older indexes, which keeps the previous behaviour.
    if let Some(stored) = get_meta(conn, EMBED_MODEL_KEY)? {
        let current = embedder.model_id();
        if stored != current {
            eprintln!(
                "warn: embeddings were built with model {stored:?} but the current model is \
                 {current:?}; using BM25 seeds only (re-run `contextsmith index`)"
            );
            return Ok((bm25.to_vec(), false));
        }
    }
    let query_vec = embedder
        .embed(&[task.to_string()], EmbedMode::Search)?
        .into_iter()
        .next()
        .unwrap_or_default();
    // An empty query vector, or one whose dimension differs from the stored
    // vectors (e.g. the model changed), would yield meaningless scores; fall
    // back to BM25 only. Stored vectors must all share one valid length
    // (multiple of 4 bytes) equal to the query dimension.
    let (distinct_lens, min_len): (i64, i64) = conn.query_row(
        "SELECT COUNT(DISTINCT length(vector)), MIN(length(vector)) FROM embeddings",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let consistent =
        distinct_lens == 1 && min_len % 4 == 0 && min_len / 4 == query_vec.len() as i64;
    if query_vec.is_empty() || !consistent {
        eprintln!("warn: query embedding empty or dimension mismatch; using BM25 seeds only");
        return Ok((bm25.to_vec(), false));
    }
    // A NaN/inf query makes every cosine score NaN, and `search_vectors` drops
    // those rows, so fusion would be BM25 only anyway. Say so, and report the
    // mode as BM25 instead of Fused.
    if has_non_finite(&query_vec) {
        eprintln!("warn: query embedding contains non-finite values; using BM25 seeds only");
        return Ok((bm25.to_vec(), false));
    }
    // Fetch top_n * 3 vector candidates before RRF so that BM25-high-ranked
    // files that sit just outside `top_n` in the vector list still participate
    // in fusion. The final result is still truncated to `top_n` by rrf_fuse.
    //
    // Blank or unreadable files are dropped by `usable` after the cut. When that
    // leaves fewer than `top_n` vector seeds, rank again with twice the candidates
    // (like `readable_bm25`), until enough remain, the ranking has no more rows, or
    // `SEARCH_VECTORS_MAX` is reached (#635). The ranking is a prefix of the same
    // order every time, so only the new tail is judged.
    let mut fetch = top_n.saturating_mul(3);
    let mut vector: Vec<(i64, f32)> = Vec::new();
    let mut judged = 0usize;
    loop {
        let ranked = search_vectors(conn, &query_vec, fetch)?;
        // Every stored vector was left out (from an older version of its file, or
        // non-finite): no vector ranking took part, so this is BM25 only (#644).
        // This is decided on the first, unfiltered ranking, as before.
        if ranked.is_empty() && fetch > 0 {
            eprintln!("warn: no usable stored vector (stale or non-finite); using BM25 seeds only");
            return Ok((bm25.to_vec(), false));
        }
        // Another process may rewrite the embeddings between two rankings, so the new
        // one can be shorter than what was already judged.
        vector.extend(
            ranked
                .get(judged..)
                .unwrap_or_default()
                .iter()
                .copied()
                .filter(|&(id, _)| usable(id)),
        );
        let exhausted = ranked.len() < fetch.min(SEARCH_VECTORS_MAX);
        judged = ranked.len();
        if vector.len() >= top_n || exhausted || fetch >= SEARCH_VECTORS_MAX {
            break;
        }
        fetch = fetch.saturating_mul(2).clamp(1, SEARCH_VECTORS_MAX);
    }
    Ok((rrf_fuse(&[bm25, &vector], 60.0, top_n), true))
}

/// HTTP embedding client for the MINIPC embedding-svc (e5, :9092).
///
/// API contract: `POST {url}/embed/batch` with
/// `{"collection": <str>, "texts": [..], "mode": "index"|"search"}` returning
/// `{"vectors": [[..], ..], "dim", "model", ...}`. Auth via `X-API-Key`.
///
/// Configure via env (aligned with the memory-ingest / search-engine ecosystem):
///   - `EMBEDDING_SVC_URL`     (required, e.g. http://embedding-svc.local:9092)
///   - `EMBEDDING_API_KEY`     (optional, sent as `X-API-Key`)
///   - `EMBEDDING_COLLECTION`  (optional, default `context-smith`; must be a
///     collection registered on the service)
///   - `EMBEDDING_TIMEOUT_SECS` (optional, read timeout in seconds; default 30)
///   - `EMBEDDING_ALLOW_INSECURE` (optional; plain `http://` to a non-loopback
///     host is refused unless this is `1`, because the API key and file contents
///     would be sent unencrypted; prefer `https://`)
///
/// Requests use a 5-second connect timeout and a configurable read timeout
/// (default 30 s). Transient errors (connection reset, 5xx, 408/425/429) are
/// retried; each chunk is attempted at most 3 times (2 retries, waiting 1 s then
/// 2 s). Other 4xx responses (e.g. 401/403/404) and 200 responses with an
/// undecodable body are not retried.
#[cfg(feature = "remote-embed")]
pub struct RemoteEmbedder {
    url: String,
    api_key: Option<zeroize::Zeroizing<String>>,
    collection: String,
    /// Read timeout applied to every HTTP request.
    timeout: std::time::Duration,
}

/// Connect timeout for the ureq agent (fixed).
#[cfg(feature = "remote-embed")]
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Default read timeout when `EMBEDDING_TIMEOUT_SECS` is not set.
#[cfg(feature = "remote-embed")]
const DEFAULT_READ_TIMEOUT_SECS: u64 = 30;
/// Maximum number of attempts per chunk (1 initial + 2 retries).
#[cfg(feature = "remote-embed")]
const MAX_ATTEMPTS: u32 = 3;
/// Upper bound on an embedding response body (same as ureq's `into_string`).
#[cfg(feature = "remote-embed")]
const MAX_RESPONSE_BYTES: u64 = 10 * 1024 * 1024;

/// Read the response body with a hard size cap, then parse it as JSON.
#[cfg(feature = "remote-embed")]
fn read_json_limited<T: serde::de::DeserializeOwned>(
    resp: ureq::http::Response<ureq::Body>,
) -> Result<T> {
    use std::io::Read;
    let mut buf = Vec::new();
    resp.into_body()
        .into_reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_RESPONSE_BYTES {
        anyhow::bail!("response body too large (limit {MAX_RESPONSE_BYTES} bytes)");
    }
    Ok(serde_json::from_slice(&buf)?)
}

/// Replace the `user:pass@` part of every `scheme://user:pass@host` URL in `s`
/// with `***@`, so credentials never reach stderr or CI logs.
#[cfg(feature = "remote-embed")]
fn redact_url_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(tail.len());
        let (authority, after) = tail.split_at(end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// True when `url` is plain `http://` to a host that is not loopback, i.e. the
/// `X-API-Key` and the embedded source text would cross the network unencrypted.
#[cfg(feature = "remote-embed")]
fn is_insecure_remote(url: &str) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let url = url.trim();
    let Some(rest) = url
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &url[7..])
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => hostport.split(':').next().unwrap_or(""),
    };
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<Ipv4Addr>().is_ok_and(|a| a.is_loopback())
        || host.parse::<Ipv6Addr>().is_ok_and(|a| a.is_loopback());
    !loopback
}

#[cfg(feature = "remote-embed")]
impl RemoteEmbedder {
    /// Construct from env; returns `Ok(None)` if `EMBEDDING_SVC_URL` is unset, empty, or whitespace-only.
    ///
    /// Fails closed: plain `http://` to a non-loopback host returns an error (nothing
    /// is sent) because the API key and file contents would travel unencrypted.
    /// Prefer `https://`; set `EMBEDDING_ALLOW_INSECURE=1` to allow it on a trusted
    /// network (a warning is still printed to stderr).
    pub fn from_env() -> Result<Option<Self>> {
        let Ok(url) = std::env::var("EMBEDDING_SVC_URL") else {
            return Ok(None);
        };
        let url = url.trim().to_string();
        if url.is_empty() {
            return Ok(None);
        }
        if is_insecure_remote(&url) {
            if std::env::var("EMBEDDING_ALLOW_INSECURE").as_deref() != Ok("1") {
                anyhow::bail!(
                    "EMBEDDING_SVC_URL uses plain http:// to a non-loopback host; the API key \
                     and file contents would be sent unencrypted, so embeddings are disabled. \
                     Use https:// or set EMBEDDING_ALLOW_INSECURE=1 to allow it."
                );
            }
            eprintln!(
                "warning: EMBEDDING_SVC_URL uses plain http:// to a non-loopback host; \
                 the API key and file contents are sent unencrypted \
                 (allowed by EMBEDDING_ALLOW_INSECURE=1)."
            );
        }
        let timeout_secs = std::env::var("EMBEDDING_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_READ_TIMEOUT_SECS);
        Ok(Some(RemoteEmbedder {
            url: url.trim_end_matches('/').to_string(),
            api_key: std::env::var("EMBEDDING_API_KEY")
                .ok()
                .map(zeroize::Zeroizing::new),
            collection: std::env::var("EMBEDDING_COLLECTION")
                .unwrap_or_else(|_| "context-smith".to_string()),
            timeout: std::time::Duration::from_secs(timeout_secs),
        }))
    }

    /// Build a ureq agent with the configured timeouts.
    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(self.timeout))
            .timeout_recv_body(Some(self.timeout))
            // Never follow redirects: a 3xx would replay the request (and X-API-Key)
            // to an arbitrary host, possibly over plain http.
            .max_redirects(0)
            // ureq 3 reads ALL_PROXY/HTTPS_PROXY by default; ureq 2 did not. Keep the old
            // behavior so X-API-Key is not routed through an environment-chosen proxy.
            .proxy(None)
            .build()
            .into()
    }
}

#[cfg(feature = "remote-embed")]
impl Embedder for RemoteEmbedder {
    fn model_id(&self) -> String {
        // The service picks the model per collection.
        self.collection.clone()
    }

    fn embed(&self, texts: &[String], mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
        #[derive(serde::Deserialize)]
        struct EmbedResponse {
            vectors: Vec<Vec<f32>>,
        }
        let agent = self.agent();
        let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(EMBED_BATCH) {
            let body = serde_json::json!({
                "collection": self.collection,
                "texts": chunk,
                "mode": mode.as_str(),
            });

            // Retry loop with exponential back-off on transient failures.
            let mut last_err: anyhow::Error;
            let mut attempt = 0u32;
            let resp: EmbedResponse = loop {
                let mut req = agent.post(&format!("{}/embed/batch", self.url));
                if let Some(key) = &self.api_key {
                    req = req.header("X-API-Key", key.as_str());
                }
                match req.send_json(body.clone()) {
                    // `.max_redirects(0)` makes ureq return 3xx as Ok: fail fast with a clear cause.
                    Ok(r) if r.status().is_redirection() => {
                        let loc = r
                            .headers()
                            .get("Location")
                            .and_then(|l| l.to_str().ok())
                            .map(|l| format!(" (Location: {})", redact_url_userinfo(l)))
                            .unwrap_or_default();
                        return Err(anyhow::anyhow!(
                            "embedding request failed: HTTP {} redirect not followed{loc}; \
                             point EMBEDDING_SVC_URL at the final URL",
                            r.status().as_u16()
                        ));
                    }
                    Ok(r) => match read_json_limited::<EmbedResponse>(r) {
                        Ok(parsed) => break parsed,
                        // A malformed 200 body is not transient: fail fast.
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "embedding response decode failed: {}",
                                redact_url_userinfo(&e.to_string())
                            ));
                        }
                    },
                    Err(e) => {
                        let err = anyhow::anyhow!(
                            "embedding request failed: {}",
                            redact_url_userinfo(&e.to_string())
                        );
                        // Non-retryable client errors (4xx except 408/425/429): fail fast.
                        if let ureq::Error::StatusCode(code) = &e {
                            if *code < 500 && !matches!(*code, 408 | 425 | 429) {
                                return Err(err);
                            }
                        }
                        last_err = err;
                    }
                }
                attempt += 1;
                if attempt >= MAX_ATTEMPTS {
                    return Err(last_err);
                }
                std::thread::sleep(std::time::Duration::from_secs(1u64 << (attempt - 1)));
            };

            if resp.vectors.len() != chunk.len() {
                anyhow::bail!(
                    "embedding service returned {} vectors for {} texts",
                    resp.vectors.len(),
                    chunk.len()
                );
            }
            out.extend(resp.vectors);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// Deterministic embedder: maps text length parity to two orthogonal-ish
    /// vectors so tests need no network.
    struct MockEmbedder;
    impl Embedder for MockEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|t| {
                    if t.len() % 2 == 0 {
                        vec![1.0, 0.0, 0.0]
                    } else {
                        vec![0.0, 1.0, 0.0]
                    }
                })
                .collect())
        }
    }

    #[test]
    fn blob_roundtrip_preserves_vector() {
        let v = vec![1.5f32, -2.0, 0.0, 3.25];
        assert_eq!(blob_to_vec(&vec_to_blob(&v)), v);
    }

    #[test]
    fn cosine_identical_is_one_orthogonal_is_zero() {
        assert!((cosine(&[1.0, 2.0], &[1.0, 2.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
    }

    #[test]
    fn rrf_ties_break_by_file_id_deterministically() {
        // Two opposite orderings make items i and 11-i tie exactly. Ties must come out
        // by ascending file id every time, not in HashMap iteration order.
        let fwd: Vec<(i64, f32)> = (1..=10).map(|i| (i, 0.0)).collect();
        let rev: Vec<(i64, f32)> = (1..=10).rev().map(|i| (i, 0.0)).collect();
        let expect: Vec<i64> = vec![1, 10, 2, 9, 3, 8, 4, 7, 5, 6];
        for _ in 0..50 {
            let fused = rrf_fuse(&[&fwd, &rev], 60.0, 10);
            let ids: Vec<i64> = fused.iter().map(|(id, _)| *id).collect();
            assert_eq!(ids, expect);
        }
        // The cut at top_n must not depend on iteration order either: of the tied
        // pair (2, 9) at the boundary, the lower id is kept.
        for _ in 0..50 {
            let ids: Vec<i64> = rrf_fuse(&[&fwd, &rev], 60.0, 3)
                .iter()
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(ids, vec![1, 10, 2]);
        }
    }

    #[test]
    fn rrf_rewards_agreement_across_lists() {
        // File 2 is ranked highly by both lists; file 1 only by the first.
        let bm25 = vec![(1i64, 5.0f32), (2, 4.0)];
        let vec = vec![(2i64, 0.9f32), (3, 0.8)];
        let fused = rrf_fuse(&[&bm25, &vec], 60.0, 10);
        assert_eq!(fused[0].0, 2, "item in both lists should rank first");
        let ids: Vec<i64> = fused.iter().map(|(id, _)| *id).collect();
        assert!(ids.contains(&1) && ids.contains(&3));
    }

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE files (
                 id INTEGER PRIMARY KEY, path TEXT, lang TEXT,
                 blob_sha TEXT NOT NULL DEFAULT '', indexed_sha TEXT, size INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE embeddings (
                 file_id INTEGER PRIMARY KEY,
                 vector  BLOB NOT NULL,
                 content_sha TEXT
             );
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn search_vectors_ranks_by_cosine() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (1, ?1), (2, ?2)",
            rusqlite::params![vec_to_blob(&[1.0, 0.0]), vec_to_blob(&[0.0, 1.0])],
        )
        .unwrap();
        let hits = search_vectors(&conn, &[1.0, 0.1], 10).unwrap();
        assert_eq!(hits[0].0, 1, "closest vector should rank first");
    }

    /// #617: a vector made from an older version of the file (its `content_sha`
    /// differs from the file's current `blob_sha`) must not be ranked. Rows with
    /// no `content_sha` (migrated from a DB that predates the column, still usable
    /// until replaced) and rows without a `files` row are not judged here. `--force`
    /// marks rows `reembed:<sha>` instead of clearing them (see the test below).
    #[test]
    fn search_vectors_skips_vector_of_edited_file() {
        let conn = mem_db();
        conn.execute_batch(
            "INSERT INTO files (id, path, lang, blob_sha) VALUES
                 (1, 'edited.rs', 'rust', 'new'),
                 (2, 'same.rs', 'rust', 'same'),
                 (3, 'forced.rs', 'rust', 'x');",
        )
        .unwrap();
        // The stale vector of file 1 is the closest to the query.
        for (id, v, sha) in [
            (1i64, [1.0f32, 0.0], Some("old")),
            (2, [0.8, 0.6], Some("same")),
            (3, [0.6, 0.8], None),
            (4, [0.0, 1.0], Some("no-files-row")),
        ] {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector, content_sha) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, vec_to_blob(&v), sha],
            )
            .unwrap();
        }
        let ids: Vec<i64> = search_vectors(&conn, &[1.0, 0.0], 10)
            .unwrap()
            .iter()
            .map(|h| h.0)
            .collect();
        assert_eq!(
            ids,
            vec![2, 3, 4],
            "file 1's vector is from before its edit"
        );
    }

    /// #644: `--force` stores `reembed:<old blob_sha>`; the vector is ranked only while the
    /// file still has that blob_sha.
    #[test]
    fn search_vectors_ranks_reembed_marked_vector_only_while_file_unchanged() {
        let conn = mem_db();
        conn.execute_batch(
            "INSERT INTO files (id, path, lang, blob_sha) VALUES
                 (1, 'edited.rs', 'rust', 'new'),
                 (2, 'same.rs', 'rust', 'same');",
        )
        .unwrap();
        for (id, v, sha) in [
            (1i64, [1.0f32, 0.0], "reembed:old"),
            (2, [0.8, 0.6], "reembed:same"),
        ] {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector, content_sha) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, vec_to_blob(&v), sha],
            )
            .unwrap();
        }
        let ids: Vec<i64> = search_vectors(&conn, &[1.0, 0.0], 10)
            .unwrap()
            .iter()
            .map(|h| h.0)
            .collect();
        assert_eq!(ids, vec![2]);
    }

    #[test]
    fn search_vectors_nan_vector_does_not_panic_or_lead() {
        let conn = mem_db();
        // Many NaN rows plus finite rows: NaN scores must be dropped, not ranked.
        for id in 1..=40i64 {
            let v = if id % 2 == 0 {
                [f32::NAN, f32::NAN]
            } else {
                [1.0, id as f32 / 100.0]
            };
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&v)],
            )
            .unwrap();
        }
        let hits = search_vectors(&conn, &[1.0, 0.0], 5).unwrap();
        // Finite rows are the odd ids; cosine falls as id grows, so the exact
        // top 5 are 1,3,5,7,9 and no NaN row (even id) may appear or lead.
        let ids: Vec<i64> = hits.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 3, 5, 7, 9]);
        assert!(hits.iter().all(|(_, s)| !s.is_nan()));
    }

    #[test]
    fn search_vectors_ties_break_by_file_id() {
        let conn = mem_db();
        // Identical vectors => identical scores; insert in scrambled order.
        for id in [7i64, 3, 9, 1, 5, 8, 2, 6, 4, 10] {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&[1.0, 0.0])],
            )
            .unwrap();
        }
        for _ in 0..20 {
            let all: Vec<i64> = search_vectors(&conn, &[1.0, 0.0], 10)
                .unwrap()
                .iter()
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(all, (1..=10).collect::<Vec<i64>>());
            // The cut at top_n keeps the lowest ids among ties.
            let cut: Vec<i64> = search_vectors(&conn, &[1.0, 0.0], 4)
                .unwrap()
                .iter()
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(cut, vec![1, 2, 3, 4]);
        }
    }

    /// Ties, NaN rows and the `SEARCH_VECTORS_MAX` cap together: the result is the first
    /// `top_n` of the non-NaN rows ordered by (score desc, file_id asc).
    #[test]
    fn search_vectors_orders_ties_nan_and_cap_like_a_full_sort() {
        let conn = mem_db();
        let total = 5_000i64;
        let tx = conn.unchecked_transaction().unwrap();
        for id in 1..=total {
            // Score classes by `id % 4` (class 0 is the best); every third row is NaN.
            let v = if id % 3 == 0 {
                [f32::NAN, f32::NAN]
            } else {
                [1.0, (id % 4) as f32]
            };
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&v)],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let mut want: Vec<i64> = (1..=total).filter(|id| id % 3 != 0).collect();
        want.sort_by_key(|&id| (id % 4, id));
        for n in [0usize, 1, 7, 100, 1_000, 3_000, 3_001, usize::MAX] {
            let got = search_vectors(&conn, &[1.0, 0.0], n).unwrap();
            let ids: Vec<i64> = got.iter().map(|(id, _)| *id).collect();
            let take = n.min(SEARCH_VECTORS_MAX).min(want.len());
            assert_eq!(ids, want[..take], "top_n={n}");
            assert!(got.windows(2).all(|w| w[0].1 >= w[1].1), "top_n={n}");
        }
    }

    #[test]
    fn rrf_fuse_nan_k_does_not_panic() {
        let r: Vec<(i64, f32)> = (1..=30).map(|i| (i, 1.0)).collect();
        let out = rrf_fuse(&[&r], f64::NAN, 10);
        assert!(out.is_empty(), "NaN-scored entries are dropped");
    }

    #[test]
    fn fuse_seeds_returns_bm25_when_no_embeddings() {
        let conn = mem_db();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(&conn, &MockEmbedder, "task", &bm25, 10).unwrap();
        assert_eq!(out, bm25, "no embeddings → BM25 seeds unchanged");
    }

    #[test]
    fn search_vectors_excludes_dim_mismatched_rows() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (1, ?1), (2, ?2)",
            rusqlite::params![vec_to_blob(&[-1.0, 0.0]), vec_to_blob(&[1.0, 0.0, 0.0])],
        )
        .unwrap();
        let hits = search_vectors(&conn, &[1.0, 0.0], 10).unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.0).collect();
        assert_eq!(ids, vec![1], "mismatched row must not enter the ranking");
    }

    #[test]
    fn fuse_seeds_falls_back_on_mixed_stored_dims() {
        let conn = conn_with_two_dim_vectors();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (3, ?1)",
            rusqlite::params![vec_to_blob(&[1.0, 0.0, 0.0])],
        )
        .unwrap();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(&conn, &FixedEmbedder(vec![1.0, 0.0]), "task", &bm25, 10).unwrap();
        assert_eq!(out, bm25);
    }

    #[test]
    fn fuse_seeds_falls_back_on_malformed_blob() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (1, ?1)",
            rusqlite::params![vec![0u8; 9]],
        )
        .unwrap();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(&conn, &FixedEmbedder(vec![0.0, 0.0]), "task", &bm25, 10).unwrap();
        assert_eq!(out, bm25);
    }

    #[test]
    fn fuse_seeds_with_status_reports_fusion() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 1.0f32)];
        let (_, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            10,
            &|_| true,
        )
        .unwrap();
        assert!(fused);
        let (out, fused) =
            fuse_seeds_with_status(&conn, &FixedEmbedder(vec![1.0]), "t", &bm25, 10, &|_| true)
                .unwrap();
        assert!(!fused);
        assert_eq!(out, bm25);
    }

    #[test]
    fn cosine_length_mismatch_is_zero() {
        assert_eq!(cosine(&[1.0, 0.0], &[1.0, 0.0, 0.0]), 0.0);
        assert_eq!(cosine(&[], &[1.0]), 0.0);
    }

    /// Embedder returning a fixed vector (possibly empty) for every text.
    struct FixedEmbedder(Vec<f32>);
    impl Embedder for FixedEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| self.0.clone()).collect())
        }
    }

    /// Embedder that returns one vector too few.
    struct ShortEmbedder;
    impl Embedder for ShortEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().skip(1).map(|_| vec![1.0, 0.0]).collect())
        }
    }

    fn conn_with_two_dim_vectors() -> Connection {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (1, ?1), (2, ?2)",
            rusqlite::params![vec_to_blob(&[1.0, 0.0]), vec_to_blob(&[0.0, 1.0])],
        )
        .unwrap();
        conn
    }

    /// #644: when every stored vector is from an older version of its file, none
    /// is ranked, so fusion did not happen and must not be reported.
    #[test]
    fn fuse_seeds_with_status_not_fused_when_all_vectors_are_stale() {
        let conn = mem_db();
        conn.execute_batch(
            "INSERT INTO files (id, path, lang, blob_sha) VALUES (1, 'a.rs', 'rust', 'new');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO embeddings (file_id, vector, content_sha) VALUES (1, ?1, 'old')",
            [vec_to_blob(&[1.0, 0.0])],
        )
        .unwrap();
        let bm25 = vec![(7i64, 1.0f32)];
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            10,
            &|_| true,
        )
        .unwrap();
        assert!(!fused);
        assert_eq!(out, bm25);
    }

    #[test]
    fn fuse_seeds_drops_vector_seeds_rejected_by_usable() {
        // #564: id 1 is the best vector match but is blank/unreadable, so it must not be a seed.
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 1.0f32)];
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            10,
            &|id| id != 1,
        )
        .unwrap();
        assert!(fused);
        let ids: Vec<i64> = out.iter().map(|&(id, _)| id).collect();
        assert!(!ids.contains(&1), "{ids:?}");
        assert!(ids.contains(&2) && ids.contains(&7), "{ids:?}");
    }

    /// #635: blank/unreadable files whose vectors fill the top `top_n * 3` must not use up
    /// the seed slots; the ranking is fetched again, deeper, until enough usable seeds remain.
    #[test]
    fn fuse_seeds_refetches_when_unusable_vectors_fill_the_top() {
        let conn = mem_db();
        for id in 1..=40i64 {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&[1.0, 0.0])],
            )
            .unwrap();
        }
        for id in 100..103i64 {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&[0.5, 0.5])],
            )
            .unwrap();
        }
        let bm25 = vec![(7i64, 1.0f32)];
        // top_n = 5 asks for 15 candidates, all of them among the 40 unusable ones.
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            5,
            &|id| id >= 100,
        )
        .unwrap();
        assert!(fused);
        let ids: Vec<i64> = out.iter().map(|&(id, _)| id).collect();
        assert!(
            ids.contains(&100) && ids.contains(&101) && ids.contains(&102),
            "{ids:?}"
        );
        assert!(ids.iter().all(|&id| id == 7 || id >= 100), "{ids:?}");
    }

    /// #635: if the embeddings shrink between two rankings (another process rewrote them),
    /// the second ranking is shorter than what was already judged; that must not panic.
    #[test]
    fn fuse_seeds_refetch_survives_a_shrinking_ranking() {
        let conn = mem_db();
        for id in 1..=40i64 {
            conn.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&[1.0, 0.0])],
            )
            .unwrap();
        }
        let bm25 = vec![(7i64, 1.0f32)];
        let shrunk = std::cell::Cell::new(false);
        // The first ranking holds 15 rows; while they are judged only 10 rows are left.
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            5,
            &|_| {
                if !shrunk.replace(true) {
                    conn.execute("DELETE FROM embeddings WHERE file_id > 10", [])
                        .unwrap();
                }
                false
            },
        )
        .unwrap();
        assert!(fused);
        assert_eq!(out, rrf_fuse(&[&bm25, &[]], 60.0, 5));
    }

    /// #635: the re-fetch stops at `SEARCH_VECTORS_MAX`; every ranked id is judged at most
    /// once, and a usable file below the cap is not reached.
    #[test]
    fn fuse_seeds_refetch_stops_at_search_vectors_max() {
        let conn = mem_db();
        let total = SEARCH_VECTORS_MAX as i64 + 10;
        let tx = conn.unchecked_transaction().unwrap();
        for id in 1..=total {
            tx.execute(
                "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
                rusqlite::params![id, vec_to_blob(&[1.0, 0.0])],
            )
            .unwrap();
        }
        // The only usable file ranks last.
        tx.execute(
            "INSERT INTO embeddings (file_id, vector) VALUES (?1, ?2)",
            rusqlite::params![total + 1, vec_to_blob(&[0.0, 1.0])],
        )
        .unwrap();
        tx.commit().unwrap();
        let calls = std::cell::Cell::new(0usize);
        let bm25 = vec![(7i64, 1.0f32)];
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0]),
            "t",
            &bm25,
            5,
            &|id| {
                calls.set(calls.get() + 1);
                id > total
            },
        )
        .unwrap();
        assert!(fused);
        assert_eq!(out, rrf_fuse(&[&bm25, &[]], 60.0, 5));
        assert_eq!(
            calls.get(),
            SEARCH_VECTORS_MAX,
            "judged more than the cap, or twice"
        );
    }

    #[test]
    fn has_non_finite_detects_nan_and_inf() {
        assert!(has_non_finite(&[1.0, f32::NAN]));
        assert!(has_non_finite(&[f32::INFINITY, 0.0]));
        assert!(has_non_finite(&[f32::NEG_INFINITY]));
        assert!(!has_non_finite(&[1.0, -2.0, 0.0]));
        assert!(!has_non_finite(&[]));
    }

    #[test]
    fn fuse_seeds_nan_query_keeps_bm25_only_ranking() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 2.0f32), (8, 1.0)];
        let (out, fused) = fuse_seeds_with_status(
            &conn,
            &FixedEmbedder(vec![f32::NAN, 0.0]),
            "task",
            &bm25,
            10,
            &|_| true,
        )
        .unwrap();
        assert_eq!(out, bm25);
        assert!(
            !fused,
            "a non-finite query must report BM25 mode, not Fused"
        );
    }

    #[test]
    fn fuse_seeds_falls_back_to_bm25_on_empty_query_vector() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(&conn, &FixedEmbedder(vec![]), "task", &bm25, 10).unwrap();
        assert_eq!(out, bm25);
    }

    #[test]
    fn fuse_seeds_falls_back_to_bm25_on_dim_mismatch() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(
            &conn,
            &FixedEmbedder(vec![1.0, 0.0, 0.0]),
            "task",
            &bm25,
            10,
        )
        .unwrap();
        assert_eq!(out, bm25);
    }

    #[test]
    fn populate_embeddings_errors_on_count_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn b() {}").unwrap();
        track_all(dir.path());
        let db = index_db_with_files(&[("a.rs", "sha-a"), ("b.rs", "sha-b")]);
        let r = populate_embeddings(dir.path(), &ShortEmbedder, &db);
        assert!(r.is_err(), "count mismatch must be an error");
        assert!(!has_embeddings(db.connection()).unwrap());
    }

    /// #231: a failing COMMIT (deferred FK violation raised by a trigger) must
    /// not leave the transaction open.
    #[test]
    fn populate_embeddings_rolls_back_when_commit_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        track_all(dir.path());
        let db = index_db_with_files(&[("a.rs", "sha-a")]);
        db.connection()
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE fk_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE fk_child (r INTEGER REFERENCES fk_parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER defer_fk AFTER INSERT ON embeddings
                 BEGIN INSERT INTO fk_child VALUES (999); END;",
            )
            .unwrap();
        let r = populate_embeddings(dir.path(), &MockEmbedder, &db);
        assert!(r.is_err(), "COMMIT failure must surface as an error");
        assert!(db.connection().is_autocommit());
    }

    /// #303: a lock held by another connection must produce the friendly
    /// "locked by another process" message, not the raw SQLite text.
    #[test]
    fn populate_embeddings_reports_lock_when_another_connection_writes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        track_all(dir.path());
        let dbdir = tempfile::tempdir().unwrap();
        let path = dbdir.path().join("idx.db");
        {
            let db = crate::index_builder::IndexDb::open(&path).unwrap();
            db.init_schema().unwrap();
            db.connection()
                .execute(
                    "INSERT INTO files (path, lang, blob_sha, size) VALUES ('a.rs', 'rust', 'sha-a', 0)",
                    [],
                )
                .unwrap();
        }
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let db = crate::index_builder::IndexDb::open_unchecked_for_test(&path).unwrap();
        db.connection()
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        let err = populate_embeddings(dir.path(), &MockEmbedder, &db)
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked by another process"), "{err}");
        assert!(db.connection().is_autocommit());
        drop(writer);
    }

    /// `git init` `dir` and stage every file currently in it (no commit needed:
    /// embedding only requires a stage-0 index entry).
    fn track_all(dir: &std::path::Path) {
        let repo = git2::Repository::init(dir).unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        idx.write().unwrap();
    }

    /// Records every text it is asked to embed.
    struct RecordingEmbedder(std::sync::Mutex<Vec<String>>);
    impl Embedder for RecordingEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            self.0.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0]).collect())
        }
    }

    /// #447: a path listed in index.db but not tracked by git (e.g. `.env`) must
    /// never be read and sent to the embedding service.
    #[test]
    fn populate_embeddings_skips_untracked_files_listed_in_db() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        track_all(dir.path());
        std::fs::write(dir.path().join(".env"), "TOKEN=fake-secret-value").unwrap();
        let db = index_db_with_files(&[("a.rs", "sha-a"), (".env", "sha-env")]);
        let rec = RecordingEmbedder(Default::default());
        let n = populate_embeddings(dir.path(), &rec, &db).unwrap();
        assert_eq!(n, 1);
        let sent = rec.0.lock().unwrap().join("\n");
        assert!(sent.contains("fn a()"), "{sent}");
        assert!(!sent.contains("fake-secret-value"), "{sent}");
    }

    /// Build an in-memory [`crate::index_builder::IndexDb`] and populate it
    /// with `files` rows so `files_needing_embed` has something to return.
    fn index_db_with_files(file_rows: &[(&str, &str)]) -> crate::index_builder::IndexDb {
        let db = crate::index_builder::IndexDb::open_in_memory().unwrap();
        db.init_schema().unwrap();
        for (path, sha) in file_rows {
            db.connection()
                .execute(
                    "INSERT INTO files (path, lang, blob_sha, size) VALUES (?1, 'rust', ?2, 0)",
                    rusqlite::params![path, sha],
                )
                .unwrap();
        }
        db
    }

    /// Set every row's `blob_sha` to the git blob hash of the file now on disk, as the scan
    /// does: embedding stamps vectors with the hash of the text it reads, so a fixture that
    /// is meant to be "unchanged since the scan" needs the real hash.
    fn use_real_blob_shas(dir: &std::path::Path, db: &crate::index_builder::IndexDb) {
        let c = db.connection();
        let rows: Vec<(i64, String)> = c
            .prepare("SELECT id, path FROM files")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (id, path) in rows {
            let bytes = std::fs::read(dir.join(path)).unwrap();
            let sha = git2::Oid::hash_object(git2::ObjectType::Blob, &bytes).unwrap();
            c.execute(
                "UPDATE files SET blob_sha = ?1 WHERE id = ?2",
                params![sha.to_string(), id],
            )
            .unwrap();
        }
    }

    #[test]
    fn populate_embeddings_skips_unchanged_files() {
        // Write two temp files so populate_embeddings can read them.
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.rs");
        let path_b = dir.path().join("b.rs");
        std::fs::write(&path_a, "fn a() {}").unwrap();
        std::fs::write(&path_b, "fn bb() {}").unwrap();
        track_all(dir.path());

        let db = index_db_with_files(&[("a.rs", "sha-a"), ("b.rs", "sha-b")]);
        use_real_blob_shas(dir.path(), &db);

        // First run: both files need embedding.
        let n = populate_embeddings(dir.path(), &MockEmbedder, &db).unwrap();
        assert_eq!(n, 2, "both files should be embedded on first run");

        // Second run: sha unchanged → nothing re-embedded.
        let n2 = populate_embeddings(dir.path(), &MockEmbedder, &db).unwrap();
        assert_eq!(n2, 0, "no files re-embedded when sha is unchanged");

        // Simulate a content change by updating blob_sha.
        db.connection()
            .execute(
                "UPDATE files SET blob_sha = 'sha-a-v2' WHERE path = 'a.rs'",
                [],
            )
            .unwrap();
        let n3 = populate_embeddings(dir.path(), &MockEmbedder, &db).unwrap();
        assert_eq!(n3, 1, "only the changed file should be re-embedded");
    }

    struct IdEmbedder(&'static str, usize);
    impl Embedder for IdEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0; self.1]).collect())
        }
        fn model_id(&self) -> String {
            self.0.to_string()
        }
    }

    fn two_file_db() -> (tempfile::TempDir, crate::index_builder::IndexDb) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn bb() {}").unwrap();
        track_all(dir.path());
        let db = index_db_with_files(&[("a.rs", "sha-a"), ("b.rs", "sha-b")]);
        use_real_blob_shas(dir.path(), &db);
        (dir, db)
    }

    #[test]
    fn populate_embeddings_reembeds_all_when_model_changes() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap(),
            2
        );
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap(),
            0
        );
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m2", 4), &db).unwrap(),
            2
        );
        assert_eq!(get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(), Some("m2"));
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m2", 4), &db).unwrap(),
            0
        );
    }

    #[test]
    fn populate_embeddings_reembeds_all_when_dim_changes() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap(),
            2
        );
        assert_eq!(get_meta(c, EMBED_DIM_KEY).unwrap().as_deref(), Some("4"));
        // Same model name, new dimension. The dimension is only observable when
        // the embedder is called, so one file changes to trigger a call.
        std::fs::write(dir.path().join("a.rs"), "fn a2() {}").unwrap();
        use_real_blob_shas(dir.path(), &db);
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 8), &db).unwrap(),
            2
        );
        assert_eq!(get_meta(c, EMBED_DIM_KEY).unwrap().as_deref(), Some("8"));
        let lens: Vec<i64> = c
            .prepare("SELECT length(vector) FROM embeddings")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(lens, vec![32, 32]);
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 8), &db).unwrap(),
            0
        );
    }

    /// Succeeds for the first `ok_calls` calls, then fails like a dropped connection.
    struct FlakyEmbedder {
        model: &'static str,
        dim: usize,
        ok_calls: usize,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl FlakyEmbedder {
        fn new(model: &'static str, dim: usize, ok_calls: usize) -> Self {
            Self {
                model,
                dim,
                ok_calls,
                calls: Default::default(),
            }
        }
    }
    impl Embedder for FlakyEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n >= self.ok_calls {
                anyhow::bail!("fake network error");
            }
            Ok(texts.iter().map(|_| vec![1.0; self.dim]).collect())
        }
        fn model_id(&self) -> String {
            self.model.to_string()
        }
    }

    fn stored_vectors(c: &Connection) -> Vec<(i64, Vec<u8>, Option<String>)> {
        c.prepare("SELECT file_id, vector, content_sha FROM embeddings ORDER BY file_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// #644: a model change must not drop the old vectors until the new model has
    /// produced something to replace them.
    #[test]
    fn populate_embeddings_keeps_old_vectors_when_first_reembed_fails() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap();
        let before = stored_vectors(c);
        assert_eq!(before.len(), 2);

        let err =
            populate_embeddings(dir.path(), &FlakyEmbedder::new("m2", 4, 0), &db).unwrap_err();
        assert!(err.to_string().contains("fake network error"), "{err}");
        assert_eq!(stored_vectors(c), before, "old vectors were lost");
        // The old vectors still belong to m1; the model id must not claim m2.
        assert_eq!(get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(), Some("m1"));
        // Going back to the old model finds everything up to date.
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap(),
            0
        );
    }

    /// #644: the model and the dimension change together; the old vectors are
    /// replaced in one transaction with the first new batch.
    #[test]
    fn populate_embeddings_replaces_vectors_when_model_and_dim_change() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap();
        let e = FlakyEmbedder::new("m2", 8, 1);
        assert_eq!(populate_embeddings(dir.path(), &e, &db).unwrap(), 2);
        let rows = stored_vectors(c);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.1.len() == 32), "{rows:?}");
        assert_eq!(get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(), Some("m2"));
        assert_eq!(get_meta(c, EMBED_DIM_KEY).unwrap().as_deref(), Some("8"));
    }

    /// Write `files` to a new git repo and an index db listing them (blob_sha: the hash of each file).
    fn repo_and_db(files: &[(&str, &str)]) -> (tempfile::TempDir, crate::index_builder::IndexDb) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        track_all(dir.path());
        let rows: Vec<(String, String)> = files
            .iter()
            .map(|(p, _)| (p.to_string(), format!("sha-{p}")))
            .collect();
        let rows: Vec<(&str, &str)> = rows.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect();
        let db = index_db_with_files(&rows);
        use_real_blob_shas(dir.path(), &db);
        (dir, db)
    }

    fn file_id(c: &Connection, path: &str) -> i64 {
        c.query_row("SELECT id FROM files WHERE path = ?1", [path], |r| r.get(0))
            .unwrap()
    }

    /// #635: a whitespace-only (or empty) file is not sent to the embedder, and a vector it
    /// had from an earlier version is removed.
    #[test]
    fn populate_embeddings_skips_blank_files_and_drops_their_old_vectors() {
        let (dir, db) = repo_and_db(&[("a.rs", "fn a() {}"), ("blank.py", "x"), ("empty.py", "x")]);
        let c = db.connection();
        populate_embeddings(dir.path(), &RecordingEmbedder(Default::default()), &db).unwrap();
        assert_eq!(stored_vectors(c).len(), 3);
        // Both Python files become blank and a.rs changes (new blob_sha each).
        std::fs::write(dir.path().join("a.rs"), "fn a2() {}").unwrap();
        std::fs::write(dir.path().join("blank.py"), " \n\t\n").unwrap();
        std::fs::write(dir.path().join("empty.py"), "").unwrap();
        track_all(dir.path());
        c.execute("UPDATE files SET blob_sha = 'new-' || path", [])
            .unwrap();
        let rec = RecordingEmbedder(Default::default());
        assert_eq!(populate_embeddings(dir.path(), &rec, &db).unwrap(), 1);
        assert_eq!(*rec.0.lock().unwrap(), vec!["fn a2() {}".to_string()]);
        let kept: Vec<i64> = stored_vectors(c).iter().map(|r| r.0).collect();
        assert_eq!(kept, vec![file_id(c, "a.rs")]);
    }

    /// #644 (1): the file changed between the scan (which stored `blob_sha` of v1) and the
    /// embed read (v2). The vector is stamped with the hash of the text it was made from, so
    /// it does not pass for a vector of v1: it is not ranked, and the file is embedded again.
    #[test]
    fn populate_embeddings_records_hash_of_text_read() {
        let blob = |t: &str| {
            git2::Oid::hash_object(git2::ObjectType::Blob, t.as_bytes())
                .unwrap()
                .to_string()
        };
        let (v1, v2) = ("fn v1() {}", "fn v2() { let _x = 1; }");
        let (dir, db) = repo_and_db(&[("a.rs", v1)]);
        let c = db.connection();
        c.execute("UPDATE files SET blob_sha = ?1", [blob(v1)])
            .unwrap();
        // The file changes after the scan.
        std::fs::write(dir.path().join("a.rs"), v2).unwrap();

        let rec = RecordingEmbedder(Default::default());
        assert_eq!(populate_embeddings(dir.path(), &rec, &db).unwrap(), 1);
        assert_eq!(*rec.0.lock().unwrap(), vec![v2.to_string()]);

        let stored = stored_vectors(c);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].2.as_deref(), Some(blob(v2).as_str()));
        assert!(search_vectors(c, &[1.0, 0.0, 0.0], 10).unwrap().is_empty());
        let needing = db.files_needing_embed().unwrap();
        assert_eq!(needing.len(), 1, "{needing:?}");
        assert_eq!(needing[0].1, "a.rs");
    }

    /// #635 (ii): on a model change where no file is left to embed (all blank), nothing can
    /// replace the old vectors, so they go and the model id is recorded (the same as when the
    /// file list is empty). Otherwise they would be kept, labelled with the old model, forever.
    #[test]
    fn populate_embeddings_all_blank_after_model_change_drops_old_vectors() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap();
        assert_eq!(stored_vectors(c).len(), 2);
        std::fs::write(dir.path().join("a.rs"), "\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "  ").unwrap();
        track_all(dir.path());

        let rec = RecordingEmbedder(Default::default());
        assert_eq!(populate_embeddings(dir.path(), &rec, &db).unwrap(), 0);
        assert!(rec.0.lock().unwrap().is_empty());
        // RecordingEmbedder has the default model id, which differs from "m1".
        assert!(stored_vectors(c).is_empty());
        assert_eq!(
            get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(),
            Some(rec.model_id().as_str())
        );
    }

    /// #635 (ii): a file that could not be read (here: not tracked) is not "blank"; when it is
    /// all there is, the old vectors are kept as before.
    #[test]
    fn populate_embeddings_keeps_old_vectors_when_the_only_files_are_unreadable() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap();
        let before = stored_vectors(c);
        // Both files leave git's index: reading them fails.
        let repo = git2::Repository::open(dir.path()).unwrap();
        let mut idx = repo.index().unwrap();
        idx.clear().unwrap();
        idx.write().unwrap();
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m2", 4), &db).unwrap(),
            0
        );
        assert_eq!(stored_vectors(c), before);
        assert_eq!(get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(), Some("m1"));
    }

    /// #644: same hazard when only the dimension changes (found after one batch).
    #[test]
    fn populate_embeddings_keeps_old_vectors_when_dim_change_reembed_fails() {
        let (dir, db) = two_file_db();
        let c = db.connection();
        populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap();
        let before = stored_vectors(c);
        c.execute(
            "UPDATE files SET blob_sha = 'sha-a2' WHERE path = 'a.rs'",
            [],
        )
        .unwrap();
        // One call shows the new dimension, the re-embed of everything fails.
        let e = FlakyEmbedder::new("m1", 8, 1);
        populate_embeddings(dir.path(), &e, &db).unwrap_err();
        assert_eq!(stored_vectors(c), before, "old vectors were lost");
        assert_eq!(get_meta(c, EMBED_DIM_KEY).unwrap().as_deref(), Some("4"));
    }

    /// Returns `dims[i]`-long vectors for call `i` (last entry repeats); with `mixed`, the
    /// first vector of every batch gets the first dim and the rest the second.
    struct DimsEmbedder {
        dims: Vec<usize>,
        mixed: bool,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl Embedder for DimsEmbedder {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(n < 10, "embedder called {n} times: unbounded recursion?");
            let d = self.dims[n.min(self.dims.len() - 1)];
            Ok(texts
                .iter()
                .enumerate()
                .map(|(i, _)| vec![1.0; if self.mixed && i > 0 { d + 4 } else { d }])
                .collect())
        }
    }

    #[test]
    fn populate_embeddings_rejects_mixed_dims_within_batch() {
        let (dir, db) = two_file_db();
        let e = DimsEmbedder {
            dims: vec![4],
            mixed: true,
            calls: Default::default(),
        };
        let err = populate_embeddings(dir.path(), &e, &db).unwrap_err();
        assert!(err.to_string().contains("dimension"), "{err}");
        assert!(!has_embeddings(db.connection()).unwrap());
    }

    /// #644: once the first batch has replaced the old vectors, later batches
    /// only add; a failing later batch keeps what was written and never brings
    /// back or re-deletes vectors.
    #[test]
    fn populate_embeddings_replaces_only_once_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..2 * EMBED_BATCH + 1)
            .map(|i| format!("f{i:03}.rs"))
            .collect();
        for n in &names {
            std::fs::write(dir.path().join(n), "fn a() {}").unwrap();
        }
        track_all(dir.path());
        let rows: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "sha")).collect();
        let db = index_db_with_files(&rows);
        use_real_blob_shas(dir.path(), &db);
        let c = db.connection();
        let total = names.len();
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m1", 4), &db).unwrap(),
            total
        );

        // Batches 1 and 2 succeed (new dimension 8), batch 3 fails.
        let e = FlakyEmbedder::new("m2", 8, 2);
        populate_embeddings(dir.path(), &e, &db).unwrap_err();
        let kept = stored_vectors(c);
        assert_eq!(kept.len(), 2 * EMBED_BATCH, "batch 1 was deleted again");
        assert!(
            kept.iter().all(|r| r.1.len() == 32),
            "an old vector is back"
        );
        assert_eq!(get_meta(c, EMBED_MODEL_KEY).unwrap().as_deref(), Some("m2"));
        assert_eq!(get_meta(c, EMBED_DIM_KEY).unwrap().as_deref(), Some("8"));

        // The next run only fills in the missing file.
        assert_eq!(
            populate_embeddings(dir.path(), &IdEmbedder("m2", 8), &db).unwrap(),
            1
        );
        assert_eq!(stored_vectors(c).len(), total);
    }

    #[test]
    fn populate_embeddings_rejects_dim_change_between_batches() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..EMBED_BATCH + 1)
            .map(|i| format!("f{i:03}.rs"))
            .collect();
        for n in &names {
            std::fs::write(dir.path().join(n), "fn a() {}").unwrap();
        }
        track_all(dir.path());
        let rows: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "sha")).collect();
        let db = index_db_with_files(&rows);
        let e = DimsEmbedder {
            dims: vec![4, 8],
            mixed: false,
            calls: Default::default(),
        };
        let err = populate_embeddings(dir.path(), &e, &db).unwrap_err();
        assert!(err.to_string().contains("dimension"), "{err}");
        // The committed first batch is kept, not deleted.
        let n: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n as usize, EMBED_BATCH);
    }

    #[test]
    fn fuse_seeds_falls_back_when_stored_model_differs() {
        let conn = conn_with_two_dim_vectors();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, 'old-model')",
            [EMBED_MODEL_KEY],
        )
        .unwrap();
        let bm25 = vec![(7i64, 1.0f32)];
        let other = IdEmbedder("new-model", 2);
        let (out, fused) =
            fuse_seeds_with_status(&conn, &other, "task", &bm25, 10, &|_| true).unwrap();
        assert_eq!(out, bm25);
        assert!(!fused);
        // Same model id (and no stored id) keep fusing.
        let same = IdEmbedder("old-model", 2);
        assert!(
            fuse_seeds_with_status(&conn, &same, "task", &bm25, 10, &|_| true)
                .unwrap()
                .1
        );
        conn.execute("DELETE FROM meta WHERE key = ?1", [EMBED_MODEL_KEY])
            .unwrap();
        assert!(
            fuse_seeds_with_status(&conn, &other, "task", &bm25, 10, &|_| true)
                .unwrap()
                .1
        );
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn is_insecure_remote_flags_plain_http_to_non_loopback_only() {
        // Plain http to a non-loopback host sends the API key and source in clear text.
        for u in [
            "http://embedding-svc.local:9092",
            "http://10.0.0.5:9092/",
            "HTTP://example.com",
            "http://localhost.evil.example:80",
            "http://127.evil.example",
        ] {
            assert!(is_insecure_remote(u), "{u} should be flagged");
        }
        // https and loopback http are fine.
        for u in [
            "https://embedding-svc.example.com",
            "HTTPS://example.com:443",
            "http://localhost:9092",
            "http://127.0.0.1:9092",
            "http://127.1.2.3",
            "http://[::1]:9092",
            "http://user:pw@localhost:9092/x",
        ] {
            assert!(!is_insecure_remote(u), "{u} should not be flagged");
        }
    }

    /// Serve `status` for every request on a local port; returns (url, counter).
    #[cfg(feature = "remote-embed")]
    fn status_server(status: u16) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                // Read headers, then the body per Content-Length.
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
                c.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        (url, count)
    }

    #[cfg(feature = "remote-embed")]
    fn remote_requests_for_status(status: u16) -> usize {
        let (url, count) = status_server(status);
        let e = RemoteEmbedder {
            url,
            api_key: None,
            collection: "t".into(),
            timeout: std::time::Duration::from_secs(5),
        };
        assert!(e.embed(&["x".to_string()], EmbedMode::Index).is_err());
        count.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_does_not_retry_401() {
        assert_eq!(remote_requests_for_status(401), 1);
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_retries_408() {
        assert_eq!(remote_requests_for_status(408), MAX_ATTEMPTS as usize);
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_retries_503_and_429() {
        assert_eq!(remote_requests_for_status(503), MAX_ATTEMPTS as usize);
        assert_eq!(remote_requests_for_status(429), MAX_ATTEMPTS as usize);
    }

    /// The message of the error returned for a status is the same whether the
    /// request fails fast (401) or after the attempts are used up (503).
    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_error_message_for_failed_status() {
        for status in [401u16, 503] {
            let (url, _count) = status_server(status);
            let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
            assert_eq!(
                r.unwrap_err().to_string(),
                format!("embedding request failed: http status: {status}")
            );
        }
    }

    /// Serve a 200 response with `body` for every request; returns (url, counter).
    #[cfg(feature = "remote-embed")]
    fn body_server(body: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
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
                c.fetch_add(1, Ordering::SeqCst);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        (url, count)
    }

    #[cfg(feature = "remote-embed")]
    fn remote_for(url: String) -> RemoteEmbedder {
        RemoteEmbedder {
            url,
            api_key: None,
            collection: "t".into(),
            timeout: std::time::Duration::from_secs(5),
        }
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_returns_vectors_on_valid_response() {
        let (url, count) = body_server(r#"{"vectors": [[1.0, 0.5]]}"#);
        let out = remote_for(url)
            .embed(&["x".to_string()], EmbedMode::Index)
            .unwrap();
        assert_eq!(out, vec![vec![1.0f32, 0.5]]);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn redact_url_userinfo_hides_credentials() {
        assert_eq!(
            redact_url_userinfo("http://user:pw@host:80/embed/batch: boom"),
            "http://***@host:80/embed/batch: boom"
        );
        assert_eq!(
            redact_url_userinfo("see https://u@h/x?a=b@c"),
            "see https://***@h/x?a=b@c"
        );
        assert_eq!(redact_url_userinfo("http://host/a@b"), "http://host/a@b");
        assert_eq!(redact_url_userinfo("no url here"), "no url here");
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn redact_url_userinfo_handles_delimiter_chars_in_password() {
        for pw in ["p)w", "p'w", "p\"w", "p>w", "p@w", "p(w"] {
            let out = redact_url_userinfo(&format!("http://u:{pw}@host/x"));
            assert_eq!(out, "http://***@host/x", "pw: {pw}");
        }
        // URL wrapped in brackets/quotes: only the userinfo is replaced.
        assert_eq!(
            redact_url_userinfo("failed (http://user:pw@host)"),
            "failed (http://***@host)"
        );
        assert_eq!(
            redact_url_userinfo("failed 'http://user:pw@host:9/embed/batch'"),
            "failed 'http://***@host:9/embed/batch'"
        );
        // No userinfo, IPv6, no scheme: unchanged.
        assert_eq!(redact_url_userinfo("(http://host)"), "(http://host)");
        assert_eq!(
            redact_url_userinfo("http://[::1]:80/x"),
            "http://[::1]:80/x"
        );
        assert_eq!(
            redact_url_userinfo("http://u:pw@[::1]:80/x"),
            "http://***@[::1]:80/x"
        );
        assert_eq!(redact_url_userinfo("user:pw@host"), "user:pw@host");
        // Two URLs in one message.
        assert_eq!(
            redact_url_userinfo("http://a:b@h1/x -> http://c:d@h2/y"),
            "http://***@h1/x -> http://***@h2/y"
        );
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_redirect_error_hides_location_userinfo() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = write!(
                    s,
                    "HTTP/1.1 302 Found\r\nLocation: http://u:p)w@other/embed\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
        let msg = format!("{:#}", r.unwrap_err());
        assert!(msg.contains("redirect not followed"), "got: {msg}");
        assert!(!msg.contains("p)w"), "got: {msg}");
        assert!(msg.contains("http://***@other/embed"), "got: {msg}");
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_error_hides_url_userinfo() {
        let (url, _count) = status_server(404);
        let url = url.replacen("http://", "http://user:pw@", 1);
        let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
        let msg = format!("{:#}", r.unwrap_err());
        assert!(!msg.contains("user:pw"), "got: {msg}");
        assert!(!msg.contains("pw@"), "got: {msg}");
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_does_not_retry_invalid_json() {
        let (url, count) = body_server("not json at all");
        let start = std::time::Instant::now();
        let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
        let msg = format!("{:#}", r.unwrap_err());
        assert!(msg.contains("decode failed"), "got: {msg}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(start.elapsed() < std::time::Duration::from_millis(900));
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_errors_when_vector_count_differs_from_texts() {
        let (url, count) = body_server(r#"{"vectors": []}"#);
        let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
        assert!(r.is_err(), "count mismatch must be an error");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Server that records the raw (lowercased) text of every request it receives.
    #[cfg(feature = "remote-embed")]
    fn recording_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let c = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                c.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{{\"vectors\":[]}}"
                );
            }
        });
        (url, seen)
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_does_not_follow_redirects_or_leak_api_key() {
        use std::io::{Read, Write};
        let (target_url, seen) = recording_server();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = write!(
                    s,
                    "HTTP/1.1 302 Found\r\nLocation: {target_url}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        let mut e = remote_for(url);
        e.api_key = Some(zeroize::Zeroizing::new("sekret-test-key".to_string()));
        let r = e.embed(&["x".to_string()], EmbedMode::Index);
        let msg = format!("{:#}", r.expect_err("a redirect response must be an error"));
        assert!(
            msg.contains("redirect") && msg.contains("Location: "),
            "got: {msg}"
        );
        assert!(msg.contains("/steal"), "got: {msg}");
        assert!(!msg.contains("sekret-test-key"), "got: {msg}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "redirect target must receive no request: {:?}",
            seen.lock().unwrap()
        );
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn remote_embedder_rejects_oversized_response_body() {
        let pad = "a".repeat(MAX_RESPONSE_BYTES as usize + 1024);
        let body: &'static str =
            Box::leak(format!(r#"{{"vectors": [[1.0]], "pad": "{pad}"}}"#).into_boxed_str());
        let (url, count) = body_server(body);
        let r = remote_for(url).embed(&["x".to_string()], EmbedMode::Index);
        let msg = format!("{:#}", r.expect_err("oversized body must be rejected"));
        assert!(msg.contains("too large"), "got: {msg}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Serializes tests that mutate process-wide `EMBEDDING_*` env vars.
    #[cfg(feature = "remote-embed")]
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(feature = "remote-embed")]
    const EMBED_ENV: [&str; 5] = [
        "EMBEDDING_SVC_URL",
        "EMBEDDING_API_KEY",
        "EMBEDDING_COLLECTION",
        "EMBEDDING_TIMEOUT_SECS",
        "EMBEDDING_ALLOW_INSECURE",
    ];

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_returns_none_when_url_unset() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        assert!(RemoteEmbedder::from_env().unwrap().is_none());
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_returns_none_when_url_empty_or_blank() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        for v in ["", "   ", "\t\n"] {
            std::env::set_var("EMBEDDING_SVC_URL", v);
            let got = RemoteEmbedder::from_env().unwrap();
            std::env::remove_var("EMBEDDING_SVC_URL");
            assert!(got.is_none(), "{v:?} must be treated as unset");
        }
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_trims_surrounding_whitespace_in_url() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        std::env::set_var("EMBEDDING_SVC_URL", "  http://127.0.0.1:9092/ ");
        let e = RemoteEmbedder::from_env().unwrap().expect("url set");
        std::env::remove_var("EMBEDDING_SVC_URL");
        assert_eq!(e.url, "http://127.0.0.1:9092");
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_applies_defaults_and_trims_trailing_slash() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        std::env::set_var("EMBEDDING_SVC_URL", "http://127.0.0.1:9092/");
        let e = RemoteEmbedder::from_env().unwrap().expect("url set");
        std::env::remove_var("EMBEDDING_SVC_URL");
        assert_eq!(e.url, "http://127.0.0.1:9092");
        assert_eq!(e.collection, "context-smith");
        assert!(e.api_key.is_none());
        assert_eq!(
            e.timeout,
            std::time::Duration::from_secs(DEFAULT_READ_TIMEOUT_SECS)
        );
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_invalid_timeout_falls_back_to_default() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        std::env::set_var("EMBEDDING_SVC_URL", "http://127.0.0.1:9092");
        std::env::set_var("EMBEDDING_TIMEOUT_SECS", "abc");
        let e = RemoteEmbedder::from_env().unwrap().expect("url set");
        std::env::remove_var("EMBEDDING_SVC_URL");
        std::env::remove_var("EMBEDDING_TIMEOUT_SECS");
        assert_eq!(
            e.timeout,
            std::time::Duration::from_secs(DEFAULT_READ_TIMEOUT_SECS)
        );
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_refuses_insecure_http_unless_allowed() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        std::env::set_var("EMBEDDING_SVC_URL", "http://embedding-svc.example:9092");
        std::env::set_var("EMBEDDING_API_KEY", "secret");
        // Unset, and any value other than "1": refused, nothing can be sent.
        let unset = RemoteEmbedder::from_env();
        std::env::set_var("EMBEDDING_ALLOW_INSECURE", "0");
        let zero = RemoteEmbedder::from_env();
        // "1": allowed.
        std::env::set_var("EMBEDDING_ALLOW_INSECURE", "1");
        let allowed = RemoteEmbedder::from_env();
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        for r in [unset, zero] {
            let msg = format!("{:#}", r.err().expect("must fail closed"));
            assert!(msg.contains("EMBEDDING_ALLOW_INSECURE=1"), "got: {msg}");
            assert!(!msg.contains("secret"), "key must not leak: {msg}");
        }
        let e = allowed.unwrap().expect("allowed with =1");
        assert_eq!(e.url, "http://embedding-svc.example:9092");
    }

    #[cfg(feature = "remote-embed")]
    #[test]
    fn from_env_allows_https_and_loopback_http_without_flag() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        for u in [
            "https://embedding-svc.example.com",
            "http://localhost:9092",
            "http://127.0.0.1:9092",
            "http://[::1]:9092",
        ] {
            std::env::set_var("EMBEDDING_SVC_URL", u);
            let got = RemoteEmbedder::from_env();
            std::env::remove_var("EMBEDDING_SVC_URL");
            assert!(got.unwrap().is_some(), "{u} must be accepted");
        }
    }

    // ---- rrf_fuse boundaries ----

    #[test]
    fn rrf_fuse_no_rankings_returns_empty() {
        assert!(rrf_fuse(&[], 60.0, 10).is_empty());
    }

    #[test]
    fn rrf_fuse_empty_lists_return_empty() {
        let empty: Vec<(i64, f32)> = vec![];
        assert!(rrf_fuse(&[&empty, &empty], 60.0, 10).is_empty());
    }

    #[test]
    fn rrf_fuse_top_n_zero_returns_empty() {
        let a = vec![(1i64, 1.0f32), (2, 0.5)];
        assert!(rrf_fuse(&[&a], 60.0, 0).is_empty());
    }

    #[test]
    fn rrf_fuse_k_zero_scores_by_reciprocal_rank() {
        let a = vec![(1i64, 0.0f32), (2, 0.0)];
        let out = rrf_fuse(&[&a], 0.0, 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, 1);
        assert!((out[0].1 - 1.0).abs() < 1e-6, "1/(0+1) = 1");
        assert!((out[1].1 - 0.5).abs() < 1e-6, "1/(0+2) = 0.5");
    }

    // ---- search_vectors boundaries ----

    #[test]
    fn search_vectors_empty_db_returns_empty() {
        let conn = mem_db();
        assert!(search_vectors(&conn, &[1.0, 0.0], 10).unwrap().is_empty());
    }

    #[test]
    fn search_vectors_top_n_zero_returns_empty() {
        let conn = conn_with_two_dim_vectors();
        assert!(search_vectors(&conn, &[1.0, 0.0], 0).unwrap().is_empty());
    }

    // ---- fuse_seeds with embeddings / embedder failure ----

    /// Embedder that always fails (service down).
    struct FailingEmbedder;
    impl Embedder for FailingEmbedder {
        fn embed(&self, _texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            anyhow::bail!("embedding service unavailable")
        }
    }

    #[test]
    fn fuse_seeds_returns_err_when_embedder_fails_and_embeddings_exist() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(7i64, 1.0f32)];
        let r = fuse_seeds(&conn, &FailingEmbedder, "task", &bm25, 10);
        assert!(r.is_err(), "caller relies on Err to fall back to BM25");
    }

    #[test]
    fn fuse_seeds_does_not_call_embedder_when_no_embeddings() {
        let conn = mem_db();
        let bm25 = vec![(7i64, 1.0f32)];
        let out = fuse_seeds(&conn, &FailingEmbedder, "task", &bm25, 10).unwrap();
        assert_eq!(out, bm25);
    }

    #[test]
    fn fuse_seeds_fuses_vector_hits_with_bm25_via_rrf() {
        let conn = conn_with_two_dim_vectors();
        // File 2 is ranked first by BM25 and 2nd by vectors; file 1 is first by vectors.
        let bm25 = vec![(2i64, 1.0f32), (7, 0.5)];
        let out = fuse_seeds(&conn, &FixedEmbedder(vec![1.0, 0.0]), "t", &bm25, 10).unwrap();
        let ids: Vec<i64> = out.iter().map(|(id, _)| *id).collect();
        // 2: 1/61 + 1/62, 1: 1/61, 7: 1/62.
        assert_eq!(ids, vec![2, 1, 7]);
    }

    #[test]
    fn fuse_seeds_truncates_fused_result_to_top_n() {
        let conn = conn_with_two_dim_vectors();
        let bm25 = vec![(2i64, 1.0f32), (7, 0.5)];
        let out = fuse_seeds(&conn, &FixedEmbedder(vec![1.0, 0.0]), "t", &bm25, 1).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, 2);
    }

    // ---- populate_embeddings failures ----

    #[test]
    fn populate_embeddings_propagates_embedder_error_and_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        track_all(dir.path());
        let db = index_db_with_files(&[("a.rs", "sha-a")]);
        let r = populate_embeddings(dir.path(), &FailingEmbedder, &db);
        assert!(r.is_err());
        assert!(!has_embeddings(db.connection()).unwrap());
    }

    /// Embedder that succeeds for the first batch and fails afterwards.
    struct FailOnSecondCall(std::sync::atomic::AtomicUsize);
    impl Embedder for FailOnSecondCall {
        fn embed(&self, texts: &[String], _mode: EmbedMode) -> Result<Vec<Vec<f32>>> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1 {
                anyhow::bail!("embedding service unavailable");
            }
            Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0]).collect())
        }
    }

    #[test]
    fn populate_embeddings_second_batch_failure_returns_err_keeps_first_batch() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..EMBED_BATCH + 1).map(|i| format!("f{i}.rs")).collect();
        for n in &names {
            std::fs::write(dir.path().join(n), "fn f() {}").unwrap();
        }
        track_all(dir.path());
        let rows: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "sha")).collect();
        let db = index_db_with_files(&rows);
        use_real_blob_shas(dir.path(), &db);
        let embedder = FailOnSecondCall(std::sync::atomic::AtomicUsize::new(0));
        let r = populate_embeddings(dir.path(), &embedder, &db);
        assert!(r.is_err(), "later batch failure must surface");
        let stored: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, EMBED_BATCH as i64, "first batch stays committed");
        // A retry only needs to embed the remaining file.
        let n = populate_embeddings(dir.path(), &MockEmbedder, &db).unwrap();
        assert_eq!(n, 1);
    }

    // ---- embed_index: the three outcomes `index` branches on (#633) ----

    /// One tracked file `a.rs` plus an index.db row for it.
    #[cfg(feature = "remote-embed")]
    fn one_file_repo_and_db() -> (tempfile::TempDir, crate::index_builder::IndexDb) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        track_all(dir.path());
        let db = index_db_with_files(&[("a.rs", "sha-a")]);
        (dir, db)
    }

    /// `EMBEDDING_SVC_URL` unset: nothing is attempted and `index` prints its
    /// "skipping embeddings" note.
    #[cfg(feature = "remote-embed")]
    #[test]
    fn embed_index_returns_none_when_url_unset() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        let (dir, db) = one_file_repo_and_db();
        let repo = crate::GitRepo::new(dir.path()).unwrap();
        let got = embed_index(&repo, &db);
        assert!(got.is_none(), "unset URL must be None, got {got:?}");
        assert!(!has_embeddings(db.connection()).unwrap());
    }

    /// Plain http:// to a non-loopback host without `EMBEDDING_ALLOW_INSECURE`:
    /// refused as `Some(Err)` (not `None`, not `Ok`), and nothing is stored.
    #[cfg(feature = "remote-embed")]
    #[test]
    fn embed_index_returns_err_for_insecure_remote_url() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        std::env::set_var("EMBEDDING_SVC_URL", "http://example.com");
        let (dir, db) = one_file_repo_and_db();
        let repo = crate::GitRepo::new(dir.path()).unwrap();
        let got = embed_index(&repo, &db);
        std::env::remove_var("EMBEDDING_SVC_URL");
        let err = got
            .expect("a configured URL must not be None")
            .expect_err("insecure remote must be refused");
        assert!(
            format!("{err:#}").contains("EMBEDDING_ALLOW_INSECURE=1"),
            "got: {err:#}"
        );
        assert!(!has_embeddings(db.connection()).unwrap());
    }

    /// A reachable loopback service: `Some(Ok(n))` with the number of files
    /// embedded, and the vector is stored.
    #[cfg(feature = "remote-embed")]
    #[test]
    fn embed_index_returns_ok_count_when_service_answers() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for k in EMBED_ENV {
            std::env::remove_var(k);
        }
        let (url, count) = body_server(r#"{"vectors": [[1.0, 0.5]]}"#);
        std::env::set_var("EMBEDDING_SVC_URL", &url);
        let (dir, db) = one_file_repo_and_db();
        let repo = crate::GitRepo::new(dir.path()).unwrap();
        let got = embed_index(&repo, &db);
        std::env::remove_var("EMBEDDING_SVC_URL");
        let n = got
            .expect("a configured URL must not be None")
            .expect("service answered");
        assert_eq!(n, 1);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(has_embeddings(db.connection()).unwrap());
    }
}

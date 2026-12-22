# Data Model — ContextSmith

## インデックス DB (SQLite: `.contextsmith/index.db`)

すべてのテーブルを 1 ファイルに統合する。小規模リポジトリなら git 管理対象にして共有可能。

```sql
CREATE TABLE files (
    id       INTEGER PRIMARY KEY,
    path     TEXT NOT NULL UNIQUE,
    lang     TEXT NOT NULL,          -- "rust" | "python" | "go" | "typescript" | "javascript" | "ruby" | "unknown"
    blob_sha    TEXT NOT NULL,
    indexed_sha TEXT,               -- 抽出・FTS を最後に反映した blob_sha(増分インデックスの判定用)
    size        INTEGER NOT NULL
);

CREATE TABLE symbols (
    id      INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id),
    name    TEXT NOT NULL,
    kind    TEXT NOT NULL            -- "function" | "struct" | "class" | "impl" | "import"
);

CREATE TABLE deps (
    from_file INTEGER NOT NULL REFERENCES files(id),
    to_file   INTEGER NOT NULL REFERENCES files(id),
    PRIMARY KEY (from_file, to_file)
);

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
    -- repo_root: canonicalize 済みの絶対パス
    -- indexed_at: ISO 8601 タイムスタンプ
);

-- BM25 検索（ファイルパス）
CREATE VIRTUAL TABLE fts_path USING fts5(file_id UNINDEXED, path);

-- BM25 検索（シンボル名）。1 シンボル 1 行
-- name には tokenize_code() でプリトークナイズした文字列を格納
CREATE VIRTUAL TABLE fts_symbols USING fts5(file_id UNINDEXED, name);

-- BM25 検索（ファイル本文）
-- content にはオリジナルのファイル内容をそのまま格納
CREATE VIRTUAL TABLE fts_body USING fts5(file_id UNINDEXED, content);

-- BM25 検索（CJK の bigram）。unicode61 は CJK を分かち書きしないため、本文中の CJK の連続を
-- 2 文字ずつ(1 文字ならそのまま)空白区切りにして格納する。CJK を含まないファイルは行を作らない。
-- クエリ側は CJK の連続と、その bigram を OR で検索する(tokenizer.rs の cjk_grams を両側で共有)。
CREATE VIRTUAL TABLE fts_cjk USING fts5(file_id UNINDEXED, content);
-- fts_cjk の追加で EXTRACT_VERSION が上がるため、既存の索引は次の index で 1 回再構築される。

-- 埋め込みベクトル(`remote-embed` feature のときだけ行が入る)
CREATE TABLE embeddings (
    file_id     INTEGER PRIMARY KEY REFERENCES files(id),
    vector      BLOB NOT NULL,
    content_sha TEXT                 -- 埋め込みに使った本文の sha。`reembed:<sha>` は再埋め込み待ち
);

-- 各テーブルの重みは src/search_index.rs の W_PATH / W_SYMBOLS / W_BODY を参照
```

## Rust 構造体

正本は `src/` のコード。公開 API は `src/lib.rs` が再エクスポートするものだけで、`Language` / `SymbolKind` / `Symbol` は crate 内部の型。

```rust
// src/lib.rs（crate 内部）
pub(crate) struct Symbol {
    pub file_id: i64,
    pub name:    String,
    pub kind:    SymbolKind,
}

// src/language.rs（crate 内部）
pub(crate) enum SymbolKind { Function, Struct, Class, Impl, Import }

pub(crate) enum Language { Rust, Python, Go, TypeScript, JavaScript, Ruby, Unknown }
```

## バンドル出力

```rust
// src/budget.rs（公開。#[non_exhaustive]）
pub struct Candidate {
    pub path:            PathBuf,
    pub score:           f32,
    pub content:         String,  // 予算に収まらないときは先頭からの一部(`truncated` が true)
    pub truncated:       bool,
    pub original_tokens: usize,   // 切る前のトークン数（truncated のときだけ意味を持つ）
    // file_id は crate 内部
}
// トークン数は estimate_tokens(content): ASCII は 4 文字 = 1、ASCII 以外は 1 文字 = 1

// src/bundle_writer.rs（citations.json の 1 行。直近の差分があるときは末尾に path が "(recent diff)" の行）
pub struct Citation {
    pub path:      PathBuf,
    pub score:     f32,
    pub tokens:    usize,
    pub reason:    String,
    pub truncated: bool,
}
```

## スコアリングパイプライン

```
タスク文字列
  → [FTS5 3テーブル(CJK を含むタスクでは fts_cjk も)BM25] パス + シンボル名 + 本文のテーブル別スコアを重み付き合算
      （実装: src/search_index.rs の search_bm25。重みは W_PATH / W_SYMBOLS / W_BODY）
      各テーブルの rank（負値）を MIN(rank) で割って 0〜1 に正規化してから重みを掛ける
      fts_symbols は 1 シンボル 1 行なので file_id 単位に MIN(rank) で畳んでから使う
      SELECT file_id, SUM(score) AS total FROM (
          SELECT file_id, rank / MIN(rank) OVER () * 重み FROM fts_path    WHERE path    MATCH ?
          UNION ALL
          SELECT file_id, rank / MIN(rank) OVER () * 重み FROM (fts_symbols を file_id ごとに MIN(rank))
          UNION ALL
          SELECT file_id, rank / MIN(rank) OVER () * 重み FROM fts_body    WHERE content MATCH ?
      ) GROUP BY file_id ORDER BY total DESC
  → [expand(src/expand.rs)] 上位 N ファイルを seed に双方向 BFS（depth=2。既定は bfs-capped）
      スコア減衰: parent_score × 0.5^depth
  → [BudgetAllocator] スコア降順に tokens を積み上げ、budget 超えたら打ち切り
  → [BundleWriter] Markdown + citations.json
```

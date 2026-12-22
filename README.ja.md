# context-smith

Release type: `library`

**English**: [README.md](./README.md) | **日本語**: このページ

**AI context compiler** — Git リポジトリのファイルをタスクの説明に照らして順位づけし(BM25 + 依存グラフ)、トークン予算内に収まるコンテキストバンドルを生成する CLI ツール。

```
大規模リポジトリ全体をそのまま渡す → トークンが多く、大半はタスクと無関係
              ↓
contextsmith が BM25 + 依存グラフ でファイルを順位づけ
              ↓
トークン予算に収まるバンドルを出力 → リポジトリ全体よりトークンがずっと少ない
```

バンドルが AI の回答を良くするかは**測っていません**。順位づけが正しいファイルを見つける精度は、下の「精度」に示します。

## インストール

```bash
# crates.io から（推奨）
cargo install context-smith

# ソースから
cargo install --path .
```

依存ライブラリは各 crate がソースからビルドする（C コンパイラが必要）: libgit2, tree-sitter, SQLite（SQLite は既定の `bundled-sqlite` フィーチャーによる。`--no-default-features` でビルドするとシステムの `libsqlite3` にリンクする）

## 使い方

### 1. インデックス構築

```bash
contextsmith index --repo ./my-project
```

`./my-project/.contextsmith/index.db` に SQLite インデックスを生成する。
ファイル一覧・シンボル・依存関係・BM25 全文インデックスがすべて 1 ファイルに収まる。

ファイル一覧は `HEAD` のツリーから作り、各ファイルの内容は作業ツリーから読む(git index にもあるファイルだけ)。

- `git add` しただけの新規ファイルは `HEAD` に無いので、最初のコミットまで索引に入らない。それまでは `query` / `build` で見つからない(例: `No matching files found for task: ...`)。
- `git rm --cached` したファイルは `HEAD` には残るが読まれなくなり、次の `index` で `index.db` から行が消える(言語を判別できるソースファイルの場合)。

小規模リポジトリ（目安: ソース 10MB 以下）なら `index.db` を git 管理してチーム共有できる。信頼できる入手元の `index.db` だけを使うこと(trigger / view を含むものは拒否するが、自分で作っていないファイルは削除して作り直す)。

| オプション | デフォルト | 説明 |
|---|---|---|
| `--repo <PATH>` | 必須 | 対象リポジトリのパス |
| `--out <PATH>` | `.contextsmith/index.db` | 出力先の上書き |
| `--force` | off | 内容が変わっていないファイルも含めて全件再インデックス |

`index.db` にはファイルの内容が入る。Unix では新しく作る `index.db` は権限 0600 になるが、親ディレクトリは umask のままで、既存のファイルの権限は変えない。`--out` は自分だけが使えるディレクトリに置くこと。

### 2. コンテキストバンドル生成

```bash
contextsmith build \
  --repo ./my-project \
  --task "認証エラーを調査したい" \
  --budget 30000
```

`context.bundle/` ディレクトリにバンドルを出力する。

| オプション | デフォルト | 説明 |
|---|---|---|
| `--repo <PATH>` | 必須 | 対象リポジトリのパス |
| `--task <TEXT>` | 必須 | タスクの説明 |
| `--budget <N>` | `30000` | バンドル全体のトークン上限(`task.md` + `relevant-code/`。見出しと差分を含む。差分は収まるように切り、ファイルを先に縮める)。ファイル本文が優先で、差分には残りだけが回り、まったく入らないときも `task.md` には `## Recent Diff` が省略の注記つきで出る。`task.md` の `Used` は実際の合計。予算が極端に小さく固定の見出しだけで超える場合は、本文と差分を落とし、`Used` が超過分を示す |
| `--out <PATH>` | `context.bundle` | 出力ディレクトリ |
| `--index <PATH>` | `{repo}/.contextsmith/index.db` | インデックスパス上書き(`--out` で作った場合に指定) |
| `--explain` | off | task.md に関連度スコアを表示 |
| `--diff-commits <N>` | `3` | 差分に含める直近コミット数 |
| `--no-embed` | off | インデックスに埋め込みがあっても意味検索シードを使わず BM25 のみにする(`remote-embed` feature 付きビルドでのみ有効) |

### バンドルの構造

```
context.bundle/
├── task.md           # タスク説明 + 選択ファイル一覧 + 直近 Git 差分
├── relevant-code/    # 選択されたファイルの内容（Markdown コードブロック）
└── citations.json    # ファイルごとのスコア・トークン数（機械可読）。直近の差分を含むときは末尾に `(recent diff)` の項目
```

### 3. クエリ（stdout・スクリプト/パイプ向け）

`query` は `build` と同じ選択パイプラインを実行するが、ディスクに書き込まず
stdout に出力する。CI やシェルスクリプトからの利用に適する。

```bash
# 機械可読なファイル選択結果
contextsmith query --repo . --task "認証エラー" --format json | jq '.files[].path'

# task.md 相当のサマリー
contextsmith query --repo . --task "認証エラー" --format md --explain
```

| オプション | デフォルト | 説明 |
|---|---|---|
| `--repo <PATH>` | 必須 | 対象リポジトリのパス |
| `--task <TEXT>` | 必須 | タスクの説明 |
| `--budget <N>` | `30000` | バンドル全体のトークン上限(`task.md` + `relevant-code/`。見出しと差分を含む。差分は収まるように切り、ファイルを先に縮める)。ファイル本文が優先で、差分には残りだけが回り、まったく入らないときも `task.md` には `## Recent Diff` が省略の注記つきで出る。`task.md` の `Used` は実際の合計。予算が極端に小さく固定の見出しだけで超える場合は、本文と差分を落とし、`Used` が超過分を示す |
| `--format <json\|md>` | `json` | 出力フォーマット |
| `--explain` | off | 関連度スコアを表示（md のみ） |
| `--index <PATH>` | `{repo}/.contextsmith/index.db` | インデックスパス上書き |
| `--no-embed` | off | インデックスに埋め込みがあっても意味検索シードを使わず BM25 のみにする(`remote-embed` feature 付きビルドでのみ有効) |

環境変数: `CONTEXTSMITH_EXPAND` = `bfs-capped`(既定: 1 ファイルが広げる先は最大 10 件、次数の小さい順) / `bfs`(従来の素の BFS)。依存スコアの広げ方を切り替える。

JSON 出力は `{ task, budget, used_tokens, files: [{ path, score, tokens, truncated }] }` 形式。`truncated` は残り予算に収めるためファイルを切り詰めた場合に `true`。

### 埋め込みサービス(opt-in の `remote-embed` ビルド)

`--features remote-embed` 付きでビルドしたときだけ読まれる。`EMBEDDING_SVC_URL` が無ければ BM25 のみ。

| 変数 | 既定 | 説明 |
|---|---|---|
| `EMBEDDING_SVC_URL` | 未設定(埋め込みなし) | 埋め込みサービスのベース URL(`POST {url}/embed/batch`)。空・空白のみは未設定扱い |
| `EMBEDDING_API_KEY` | なし | `X-API-Key` ヘッダで送る |
| `EMBEDDING_COLLECTION` | `context-smith` | 使うコレクション。サービス側に登録済みであること |
| `EMBEDDING_TIMEOUT_SECS` | `30` | 読み取りタイムアウト(秒)。接続タイムアウトは 5 秒固定。一時的なエラーはチャンクごとに最大 3 回まで試行 |
| `EMBEDDING_ALLOW_INSECURE` | 未設定 | `1` でループバック以外への平文 `http://` を許可(未設定なら拒否。API キーとファイル本文が暗号化されずに送られるため。`https://` を推奨) |

## アーキテクチャ

```
contextsmith index          contextsmith build
      │                           │
      ▼                           ▼
 [GitRepo::scan_with_skipped()]  [search_bm25()]   ← FTS5 UNION ALL
 [SymbolExtractor]               [expand()]        ← SQL ベース BFS(既定は bfs-capped)
 [reindex_file_content()]        [allocate()]      ← greedy budget
 [build_deps_in_tx()]            [write_bundle()]  ← Markdown + JSON
      │
      ▼
 .contextsmith/index.db (SQLite)
 ├── files        — パス・言語・作業ツリーの内容の blob SHA(未コミットの編集も索引に反映。対象は HEAD で追跡中のファイル)
 ├── symbols      — 関数/構造体/クラス名と種別
 ├── deps         — ファイル間の import 依存グラフ
 ├── meta         — repo_root・indexed_at
 ├── fts_path     — FTS5 (トークン化したファイルパス、BM25 weight ×3)
 ├── fts_symbols  — FTS5 (pre-tokenized、シンボル 1 件 1 行、BM25 weight ×0.5)
 ├── fts_body     — FTS5 (ファイル本文、BM25 weight ×1)
 └── fts_cjk      — FTS5 (日本語・中国語・韓国語の 2 文字ずつの組(bigram)のみ、BM25 weight ×1。CJK を含まないファイルは行なし)
```

### スコアリングパイプライン

1. **BM25 検索** — タスク文字列で `fts_path`（重み×3）・`fts_symbols`（重み×0.5、ファイルごとに最良の一致）・`fts_body`（重み×1）・（タスクに CJK を含むときは）`fts_cjk`（重み×1）を UNION ALL で検索、上位 20 件を seed として取得。タスクが 9 語以上(重複除く)のときは、先に出現ファイル数が少ない順の上位 8 語に絞る(一般語が固有の語を埋もれさせないため)
2. **依存グラフ BFS** — seed ファイルから bidirectional BFS（depth=2）でスコアを伝播（hop ごとに ×0.5 減衰）。既定では 1 ファイルが広げる先は最大 10 件で、次数の小さい順（`CONTEXTSMITH_EXPAND` = `bfs-capped`（既定）/ `bfs`（従来の素の BFS）で切替。詳細は上の「クエリ」節）
3. **greedy 配分** — スコア降順に token 数を積み上げ、budget を超えたら打ち切り
4. **バンドル出力** — 選択ファイルを Markdown に展開し、直近 Git 差分とともに出力

## 対応言語

| 言語 | シンボル抽出 | import 依存解析 |
|---|---|---|
| Rust | ✅ 関数/構造体/impl/use | ✅ `crate::` パス解決 |
| Python | ✅ 関数/クラス/import | ✅ モジュールパス解決 |
| Go | ✅ 関数/型/import | ✅ パッケージパス解決 |
| TypeScript | ✅ 関数/クラス/interface/type/enum/arrow/import | ✅ ES import 相対パス解決(拡張子・index.ts 補完) |
| JavaScript | ✅ 関数/クラス/arrow/import/require | ✅ ES import + CommonJS `require()` 相対パス解決 |
| Ruby | ✅ class/module/method/require (`.rb`) | ✅ `require_relative` は呼び出し元のディレクトリから、`require 'x'` は `lib/x.rb` か `x.rb` に解決(gem は解決しない) |

TypeScript は `.ts` / `.tsx` / `.mts` / `.cts`、JavaScript は `.js` / `.jsx` / `.mjs` / `.cjs` を対象とする。
bare import(`react` など node_modules パッケージ)は依存グラフには含めない。

## 精度

公開リポジトリ 9 つの、マージ済みの修正 PR で測定。Rust 5 つ(axum・clap・bat・ripgrep・fd)、Python 2 つ(scrapy・poetry)、TypeScript 2 つ(hono・zod)。タスク = その PR が閉じた Issue の題名、正解 = PR が変更したソースファイル(`src/**/*.rs`、`*.py`、`*.ts` / `*.tsx`。テストとドキュメントは除く)、インデックスは PR の**マージ前**のコミットで作成(修正の漏れ込みなし)。ファイルの内容が 50% 以上バンドルに入っている場合だけ「見つかった」と数える。比較対象は素朴な単語一致(タスクの語を含む数でファイルを並べ、パス一致は ×3 で加点、同じトークン予算を埋める)。タスク平均の再現率(recall)、context-smith / 素朴な単語一致(括弧内は差):

| リポ(タスク数) | 4k | 8k | 16k |
|---|---|---|---|
| axum (54) | 0.47 / 0.17 (+0.30) | 0.58 / 0.49 (+0.09) | 0.70 / 0.56 (+0.14) |
| clap (60) | 0.26 / 0.16 (+0.10) | 0.35 / 0.27 (+0.08) | 0.53 / 0.38 (+0.15) |
| bat (56) | 0.28 / 0.18 (+0.10) | 0.40 / 0.24 (+0.16) | 0.63 / 0.42 (+0.21) |
| ripgrep (26) | 0.15 / 0.08 (+0.07) | 0.22 / 0.19 (+0.03) | 0.49 / 0.27 (+0.22) |
| fd (74) | 0.38 / 0.25 (+0.13) | 0.57 / 0.37 (+0.20) | 0.76 / 0.69 (+0.07) |
| scrapy (59) | 0.29 / 0.19 (+0.10) | 0.45 / 0.29 (+0.16) | 0.54 / 0.47 (+0.07) |
| poetry (60) | 0.25 / 0.19 (+0.06) | 0.30 / 0.31 (-0.01) | 0.34 / 0.40 (**-0.06**) |
| hono (60) | 0.59 / 0.35 (+0.24) | 0.81 / 0.56 (+0.25) | 0.86 / 0.66 (+0.20) |
| zod (60) | 0.21 / 0.04 (+0.17) | 0.31 / 0.07 (+0.24) | 0.38 / 0.18 (+0.20) |

出典: [bench/README.md](./bench/README.md#targets-and-current-status-147)。2026-11-21 に master `53e4db1` で(poetry だけ 2026-12-04 に master `3398e84` で再測定。他の 24 セルはその日も同値)、`bfs-capped` 展開([#293](https://github.com/flipslidersand-labs/context-smith/issues/293) 以降の既定)、release ビルドのバイナリ、リポごとに 1 回、strict 指標・題名のみのタスクで測定。再現: `REPO=<clone> TASKMODE=title python3 bench/bench.py`(準備とリポごとのオプションは [bench/](./bench/README.md))。1 タスクは 0.02〜0.04 に相当するので、0.03 以下の差は誤差の範囲。

**精度の目標は未達です([#135](https://github.com/flipslidersand-labs/context-smith/issues/135) は未解決)。** 下限(どのセルでも context-smith が単語一致 − 0.02 以上)は 27 セル中 26 で成立し、満たさないのは **poetry の 16k(-0.06)** の 1 つ。価値の目標(16k で単語一致を 0.05 以上上回る)は 9 リポ中 8 で成立し、外れるのは poetry(-0.06)で、Python。Rust の数字がそのまま通用するとは考えないこと。この測定では、poetry(0.30、0.34)と hono(0.81、0.86)で 8k から 16k に recall が下がる現象は起きていない。以前の値(master `aa4ef89`、[#164](https://github.com/flipslidersand-labs/context-smith/pull/164) より前)では起きており、[bench/](./bench/README.md) に残してある。正しいファイルが事前に分かっている場合に 16k に全文で入るものの上限(ceiling)は、axum 0.97、clap 0.87、bat 0.99、scrapy 0.97、poetry 0.99、hono 1.00、zod 0.68(bench による。ripgrep と fd は記載なし)。この数字は開発版のもの。予算配分・順位づけ・シンボル採点の修正([#142](https://github.com/flipslidersand-labs/context-smith/pull/142)・[#143](https://github.com/flipslidersand-labs/context-smith/pull/143)・[#151](https://github.com/flipslidersand-labs/context-smith/pull/151)・[#162](https://github.com/flipslidersand-labs/context-smith/pull/162))と [#164](https://github.com/flipslidersand-labs/context-smith/pull/164) は crates.io の 0.4.1 に入っている。[CHANGELOG.md](./CHANGELOG.md) のそれ以降の修正は未公開。限界: BM25 のみ(埋め込みなし)、比較対象は未チューニング、リポごとに 1 回の測定。シンボルの重み(0.5)と予算配分の規則は axum・clap・bat・scrapy・poetry で開発したため、この表はそれらのリポに対して楽観的。ripgrep・fd・hono・zod は、どのパラメータの選択にも使っていない。ripgrep は正解ファイルが大きく(中央値 約 9,400 トークン。他は約 3,500)、予算配分の規則が最も効く。この数字の再現手順(スクリプト・固定した候補・指標の定義): [bench/](./bench/README.md)。未解決の点: [#135](https://github.com/flipslidersand-labs/context-smith/issues/135)。

## ステータス

| Phase | 内容 | 状態 |
|---|---|---|
| 1 | Git 走査・ファイル一覧取得 | ✅ |
| 2 | Tree-sitter シンボル抽出 (Rust/Python/Go/TS/JS/Ruby) | ✅ |
| 3 | 依存グラフ構築 (SQL ベース BFS) | ✅ |
| 4 | BM25 全文検索 (SQLite FTS5) | ✅ |
| 5 | 予算配分 + バンドル出力 | ✅ |
| 6 | 埋め込みシード + RRF 統合(opt-in の `remote-embed` feature。`EMBEDDING_SVC_URL` の外部埋め込みサービスを使う。ループバック以外への平文 `http://` は API キーとファイル本文が暗号化されずに送られるため、`EMBEDDING_ALLOW_INSECURE=1` が無ければ拒否する) | ✅(ローカル埋め込みモデルは未実装) |

## 開発

```bash
cargo test           # テストを実行
cargo clippy --all-targets
cargo fmt --all --check
```

### リリース手順

1. `Cargo.toml` の `version` を上げ、[CHANGELOG.md](./CHANGELOG.md) を更新する。
2. タグを打って push する: `git tag vX.Y.Z && git push origin vX.Y.Z`。
3. 公開する: `cargo publish`(`cargo login` で crates.io のトークンが必要。アカウントのメールアドレスは確認済みであること)。

リリース履歴は [CHANGELOG.md](./CHANGELOG.md) を参照。

## ライセンス

MIT

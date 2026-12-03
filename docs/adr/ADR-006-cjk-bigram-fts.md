# ADR-006: CJK の task は bigram テーブル(fts_cjk)で検索する

- **日付**: 2026-11-28
- **状態**: Accepted
- **関連**: [#631](https://github.com/flipslidersand-labs/context-smith/issues/631)、PR [#657](https://github.com/flipslidersand-labs/context-smith/pull/657)

## 背景

task は日本語で書かれることが多い。FTS5 の既定トークナイザ `unicode61` は空白と記号でしか区切らず、CJK を分かち書きしない。そのため連続する CJK の文字列と、ASCII 識別子に続けて書いた日本語(例 `auth_userの修正`)は、それぞれ 1 トークンになる。#631 の再現(`fn auth_user() {}` と `// 認証エラーを修正する` を入れた fts5 表)では次のとおりだった。

| MATCH の語 | 当たった件数 |
|---|---|
| `auth_user` | 1 |
| `auth_userの修正` | 0 |
| `修正する` | 0 |
| `認証エラーを修正する`(連続の全体) | 1 |

日本語を含む task は「No matching files found」になるか、順位が識別子の一致だけに偏る。

## 決定

CJK 専用の FTS5 テーブル `fts_cjk` を足し、本文中の CJK の連続を 2 文字ずつ(1 文字ならそのまま)空白区切りにして格納する。CJK を含まないファイルは行を作らない。task 側は、ASCII と CJK の境界で語を分け、CJK の連続とその bigram を OR で検索する。bigram の切り方は `src/tokenizer.rs` の `cjk_grams` で、格納側と検索側が同じ関数を使う。`fts_cjk` の重みは `fts_body` と同じ ×1。

CJK を含まない task の順位は変えない(CHANGELOG の #631 の項)。インデックス形式が変わるため `EXTRACT_VERSION` を 12 に上げ、既存の索引は次の `index` で 1 回再構築される。古い索引でも `select` / `query` は動き、再構築を促す注記が出る。

## 却下した代替案

- **`fts_body` のトークナイザを `trigram` に替える**: 2 文字の日本語語(`認証`、`修正` など)が当たらないため。出典: #631 の対応案 3。
- **辞書を使う形態素解析**: #631 の対応案には含まれておらず、却下の理由は Issue・PR から確認できない。`NEEDS_CONFIRMATION`

## トレードオフ

- `fts_cjk` の分だけ `index.db` が大きくなる(CJK を含むファイルのみ)。増加量は計測していない。`NEEDS_CONFIRMATION`
- bigram は意味の切れ目と無関係に 2 文字で切るため、無関係な語の一致が増え得る。bench(`bench/`)の task は英語のタイトルで、CJK の task での精度は未計測。

# Mithic

**Rust製 Misskey互換 APub SNS**

## セットアップ

```bash
# 環境セットアップ
cp .env.example .env
docker compose up -d --build
```

## 開発時の検証

rustup は rust-toolchain.toml で指定した Rust 1.99.0 を使用します。Linux x86_64 のネイティブビルドには clang と mold が必要です。

```sh
cargo fmt --all --check
cargo clippy --locked -p mithic-server -p shared --all-targets -- -D warnings
cargo test --locked -p mithic-server -p shared
cargo check --locked -p frontend --target wasm32-unknown-unknown
```

DB 統合テストは、データベース作成権限を持つテスト専用 PostgreSQL の接続先を DATABASE_URL に設定し、`cargo test --locked -p mithic-server db::queries -- --ignored` で実行します。SQLx がテストごとに DB を作成し、マイグレーションを適用します。

[変更内容、検証結果、互換性と残課題](REFACTORING.md)

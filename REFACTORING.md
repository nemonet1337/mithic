# Mithic 調査・実装記録

基点は nemonet1337/mithic の main、866ef27。README、TODO、CLAUDE、REVIEW、Cargo の各定義とロック、CI、Compose、nginx、各 crate と初期 SQL を照合した。AGENTS.md は見当たらない。直近の PR #74〜78 は Apalis、Tokio、SQLx、serde_json、sha2 の更新。GitHub の is:issue 検索結果は 0 件。CLAUDE の SQLx 0.8 / gloo-net 0.6 と異なり、実装側は 0.9 / 0.7。

## 変更前の分析と順序

|優先度・分類|箇所と観察|方針と期待効果|リスク・規模|
|---|---|---|---|
|P0 不具合|services/note::spawn_note_notifications → publish_notification → state → streaming。通常投稿は public/home だけだが、返信・メンション通知には宛先だけで本文が載る。notifications::list_notifications も ID で再取得する。Push の本文は送信者名|DB で現時点の閲覧可否を判定し、保存・送信・再取得で限定本文を保護|接続数に比例する照会、権限変更時の表示差・大|
|P0 不具合|queries/timeline の返信・引用、hashtags の検索と集計、dto の引用展開が対象の公開範囲を限定しない|一覧で一括判定し、公開キャッシュに限定本文を入れない|ページ件数と旧キャッシュ・中|
|P0 不具合|routes/activitypub の Create / Question / Announce が Public 固定。federation/service の配送先に未承認フォローを含む|AS2 宛先を解釈し、配布先の条件を限定|非標準宛先と既存データ・大|
|P0 リスク|routes/mod の既定 TraceLayer、nginx の既定アクセスログにクエリ付き URI が渡る|パス限定の記録でトークン露出を抑える|運用ログ形式・小|
|P1 不具合|services/note の投稿・投票定義・件数が別々に確定。vote_route で事前照会後に別トランザクションで投票|同一トランザクションと投票単位の排他で部分保存・競合を抑える|ロック待ち・中|
|P1 負債|worker の並列数 4、再試行設定 5、ホスト単位の失敗抑止。process_delivery_task が DB エラーを未発見に変換|原因保持、恒久エラーと一時エラーの区別、配送時間を制限|誤分類による配送停止・中|
|P1 不具合|streaming の認証は接続時だけ。1024 件のバスで Lagged は警告のみ。frontend/store/stream は close 時に無条件再接続し Closure を forget|送信時間の上限、セッション再確認、画面側の接続所有と解放|再接続頻度・中|
|P2 負債|services/note が routes の ID パーサに依存。メンション名を二度小文字化。error の source が空|依存方向と所有権を整理し、調査時に原因を辿れるようにする|エラー形式・小|
|P2 負債|Cargo の rand と shared の個別指定。CI はネイティブと wasm32 を分離|既存バージョンを共有し同じターゲットで検証|feature 統合・小|
|P3 未実装|共有 CreateNoteRequest に指定先の配列がない。TODO のドライブ逆引きは未完成|入力仕様・移行計画を別途検討|API 拡張・中|

順序は閲覧判定と経路別テスト、永続化、連合と配信、WASM、依存定義、全体検証。既存のマイグレーションやイベント形式を維持する。上記はコードからの判断であり、実運用上の漏えいや障害の発生を示すものではない。

## 結果の要約

通常テスト 32 件、PostgreSQL 4 件、RustFS 1 件の計 37 件が成功した。既存テストは削除せず、11 件を追加した。元の main はコンパイルに失敗したため、変更前後のテスト結果の直接比較はできない。検証コマンドを README に追記し、TODO と CLAUDE のバージョン情報および実装状況を更新した。

## 変更内容と境界

### ビルドと型

- Cargo.toml、Cargo.lock、各 crate の Cargo.toml、rust-toolchain.toml、.github/workflows/ci-build.yml を更新した。変更前は Rust 1.100.1 で apalis-redis 0.7.4 に E0277 が 5 件。Rust 1.99.0 では SQLx の動的 SQL 25 件と Apalis の API 不一致 4 件でコンパイル停止。変更前の既存テスト成功数は不明。fmt と wasm32 の check は成功した。
- Redis 上のジョブ互換性を優先し、Apalis をアダプターと同じ 0.7.4 に戻した。Rust 1.100 で変わった never type fallback に依存するため Docker と同じ 1.99.0 を指定した。SQLx 0.9 が要求する 1.94 を workspace の rust-version に反映した。全体の最小バージョンの実測は行っていない。将来は Apalis 本体と Redis アダプターの移行をキューの読み戻しテストと一緒に行う。
- SQLx 0.9 の SqlSafeStr に合わせ、db/queries の actors、drive、notes、timeline、hashtags と routes/v1 の users、notes、drive で列リストを concat! で組み立てた。カーソル値は QueryBuilder にバインドする。ドライブ検索は任意の絞り込みを省略しても同じパラメーター番号を使う。SQL 文を定数にしても、実際の列名と結果型の照合は実行時である。
- rand と shared は workspace 設定を参照し、shared の serde_json はテスト用に移した。gloo-net は HTTP、JSON、WebSocket を指定。WASM 用 getrandom は残した。cargo tree -d では rand 0.8 / 0.9 / 0.10 と gloo-net 0.6 / 0.7 等を確認した。推移依存は強制統合していない。

### 閲覧・配信・認証

- db/queries/visibility.rs と mod.rs に閲覧条件を集約。投稿者本人、公開・ホーム、承認済みフォロワー、明示指定先を区別する。双方向のブロックと投稿者の停止を確認する。ミュートはフィードと通知の表示に適用し、直接閲覧の判定から分けた。Home は従来の単体取得に合わせて匿名閲覧可能とした。
- routes/v1/notes、users、timelines、notifications、common、services/note、models/note、dto、db/cache、db/queries/notifications で閲覧条件を適用。返信・引用は LIMIT の前で絞る。公開キャッシュはキーの世代を替え、限定投稿を単体キャッシュへ保存しない。キャッシュした一覧は投稿と引用先をまとめて再照会する。表示除外後のページが指定件数より短くなる場合がある。
- services/note → events → state → routes/v1/streaming の順で流れる。投稿イベントの生成を public/home に限定。通知対象の判定後に JWT、DB セッション、埋め込まれた投稿の現時点の閲覧条件を確認する。削除では削除前の宛先情報だけを内部に残し、外部には従来どおり ID のみを送る。認可照会の障害時は接続を閉じる。書き込み上限時間は 10 秒、クライアント入力上限は 64 KiB。バスは 1024 件を維持し、Arc と OnceLock でイベントと符号化結果を共有する。同時の初回送信では符号化が競合する余地がある。
- services/push と routes/v1/push は購読先の検証、履歴と同じ配信条件の再確認、エンドポイントのログ抑制を行う。nginx.conf と routes/mod の通常アクセスログはクエリを除く。外部ロードバランサーや nginx の例外ログまでの秘匿は保証できない。
- auth、routes/v1/auth、services/user、routes/v1/users では Argon2 をブロッキングプールに移した。アクセス JWT ごとに jti を生成し、新しい refresh JWT は対応するセッションのハッシュと突き合わせる。DB 更新時も現在のトークンを比較し、並行 refresh の双方が成功しないようにした。旧形式は旧形式のセッションが残る間だけ利用できる。従来クライアントも更新後に返る新しいペアを保存する必要がある。error では SQLx と Redis の source を保持する。anyhow の文字列化が残る経路は別途整理する。
- frontend/src/app.rs、store/stream.rs はトークンに連動する Effect が WebSocket と再接続待機を所有する。接続を破棄するとイベントハンドラーも解放される。削除済み ID の集合は借用する。api/push.rs は利用しない購読レスポンスを IgnoredAny として読み捨てる。画面のデザインには触れていない。

### データ整合性と連合

- db/queries/notes、polls、follows で投稿と投票定義、件数更新を同じトランザクションで確定する。単一選択の並行投票は投票行をロックして再確認する。フォロー承認は保留中の行に限り、件数は実際の状態遷移に対して更新する。既存の不整合の再集計は行わない。リモート URI の重複はトランザクション単位の advisory lock 取得後にも確認する。URI のない Activity の同一性までは保証しない。
- federation/audience、federation/mod、routes/activitypub で受信オブジェクトの宛先を解釈する。参照したのは [ActivityPub §5.6](https://www.w3.org/TR/activitypub/#public-addressing)、[§7](https://www.w3.org/TR/activitypub/#server-to-server-interactions)、[AS2 Vocabulary](https://www.w3.org/TR/activitystreams-vocabulary/#audienceTargeting) と [AS2 Core](https://www.w3.org/TR/activitystreams-core/)。Public が to または audience にあれば Public、cc のみなら Home とするのは Mithic 側の対応方針。慣用的な actor URI + /followers を Followers とし、それ以外は明示されたローカル URI を照合する。宛先不明時は非公開に倒す。旧データで既に Public と保存されたものは元の宛先を推測して書き換えていない。
- middleware/http_signature は署名の鍵 ID、取得した鍵の所有者、Actor 文書の ID、Activity の actor を照合する。鍵キャッシュも世代を替えた。鍵が別ドキュメントにある構成、複数鍵、独自の followers URI、複数の宛先集合が混在する場合には相互運用試験が必要。
- ssrf、state、federation/service、services/push、routes/v1/drive では IP リテラルと接続に実際に使う DNS 結果を検証し、外部 HTTP には接続 10 秒・全体 30 秒の上限を設定した。GET は再検証した転送先だけをたどり、署名付き POST は転送しない。環境の HTTP プロキシを経由しないため、プロキシ必須の環境は別途検証が必要。アップロード配信に CSP sandbox を付与した。S3 公開 URL や別 CDN のレスポンスには及ばない。
- federation/service、worker、main はホスト別セマフォをクローン間で共有し、使用中のものを定期掃除で消さない。配送は承認済みの有効なフォロワーに限定する。400、404、405、410、413、415、422 は DLQ へ送り、429、タイムアウト、5xx は既存の再試行対象に残す。DLQ 失敗は上位に返す。終了時は Apalis に停止を伝え、40 秒で打ち切る。キューの長期滞留、全リトライ消尽時の保存、障害後の再配送は負荷・障害試験を要する。

## 独立提案と残課題

1. P0。過去のリモート投稿は、原文と配信先の記録を保全し、確実な宛先を復元できる場合のみ再分類する。手動承認、退避、ロールバックを含む別作業とする。メディア URL 自体のアクセス制限にはストレージと CDN の設計が必要。
2. P1。Lagged 時の再接続と REST 再取得を追加した（末尾参照）。完全な復旧を要する場合は新旧クライアント間の機能交渉、利用者別シーケンス番号、期限付き再送ログ、再接続カーソル、保持期限切れ時の再同期を別仕様とする。再送時も現在の閲覧権限を確認し、切断・重複・失効・低速接続を試験する。
3. P1。WebSocket の送信候補ごとに JWT 検証と DB 照会を行う。共有バスのコピー削減はテストで確認したが、全体が速くなったとは判断できない。接続数別の p95、プール待ち、Lagged 件数、クエリ計画を測定してから一括認可を検討する。インデックス変更はしていない。
4. P2。共有 CreateNoteRequest での指定先入力、ブラウザでのアカウント切替、外部サーバーとの署名・再送互換性を別途検証する。今回の変更でこれらの未実装機能や検証課題のすべてを解消したわけではない。

## 検証記録

ローカル検証では x86_64 Linux、Rust 1.99.0、ネイティブのリンカーは cc を使用し、デバッグ情報と incremental を無効化した。CI の clang + mold、Docker の musl、リリースビルドとは差がある。初期 SQL を無変更で適用した一時 PostgreSQL 17.12 と Redis 8.0.2 を使用した。CI の DB テストは Compose と同じ PostgreSQL 18 を指定した。

|検証|結果|
|---|---|
|cargo fmt --all --check、git diff --check|成功|
|cargo clippy --locked -p mithic-server -p shared --all-targets -- -D warnings|成功|
|cargo check --locked --workspace、cargo build --locked -p mithic-server|成功|
|cargo check および cargo build（--locked -p frontend --target wasm32-unknown-unknown）|成功。デバッグ WASM は 28,332,676 バイト。リリース用の最適化・圧縮前の値|
|RustFS put/get|初回は Docker 展開時の空き容量不足で失敗。ビルドキャッシュを整理後、同一のテストバイナリで --ignored --exact を指定して再実行し成功|
|cargo test --locked -p mithic-server -p shared|バックエンド 32 件と共有型 1 件成功。外部サービスが必要な 5 件は別実行|
|cargo test --locked -p mithic-server db::queries -- --ignored|4 件成功。承認待ち、指定先、削除時の宛先、ミュートとブロック、セッション、通知、同時投票、重複受信、フォロー件数を検証|
|2 アカウントのローカル実通信|登録、refresh のローテーションと再利用拒否、followers / specified の第三者と匿名への 403、本人の取得、第三者へのメンション通知の抑止、公開イベントの受信、フォロー後の限定通知、ログアウト後の refresh 拒否と次の配信時の WS 切断を確認。公開 TL、検索、プロフィール一覧も確認|
|nginx -t|成功。テスト用 http コンテキストに読み込み、Compose ホスト名をループバック、ログを一時パスに置換|

### 性能測定の範囲

テスト DB の既存 10 投稿に加え、トランザクション内で 1,001 ユーザー、20,000 投稿、承認済みフォロー 500 件、ブロックとミュート各 100 件を生成した。ANALYZE 後、同一条件で EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) を 21 回ずつ実施し、初回を除いた 20 回の実行時間の中央値を記録した。計測データはロールバックした。

|処理|中央値|最終回の共有バッファヒット|
|---|---:|---:|
|有効セッション、フォロー先の限定投稿 1 件の stream_access|0.273 ms|15|
|公開と限定を混ぜた許可対象 100 件の filter_feed 用 SQL|2.660 ms|180|

SQL に定数を代入した単独計測で、計画時間、接続待ち、ネットワーク、JWT、シリアライズは含まない。両方で notes_pkey の利用を確認した。導入前との比較や本番でのスループットを示す値ではない。

### 依存関係の点検

RustSec advisory-db の 9af89d8（2026-12-11）で Cargo.lock のパッケージ名、バージョン、patched、unaffected を Rust の semver で照合した。取り下げ済みは除外した。機能の到達性を実証する検査ではない。ctutils、rustix、rustls、rustls-webpki、serde_json、webpki-root-certs、url および form_urlencoded を互換範囲内で更新した。

- 残るバージョン該当は crypto-bigint 0.5.5（RUSTSEC-2026-0387）、curve25519-dalek 4.1.3（RUSTSEC-2026-0620）、rsa 0.9.10（RUSTSEC-2023-0071）、libsqlite3-sys 0.30.1（RUSTSEC-2026-0459）。最後のものはロックに存在するが、今回のサーバーの cargo tree には出なかった。暗号系は直接・推移依存と署名互換性を含めて更新計画を分ける。
- chrono、humantime、paste、proc-macro-error2 に保守終了の情報が残る。Cargo は apalis-redis 0.7.4 と proc-macro-error2 2.0.1 の将来の Rust との非互換性も警告した。警告抑制属性は追加していない。

## 追加検証と運用時の確認事項

- WebSocket で `resync=true` を指定すると、Lagged 時に接続を閉じる。未指定なら従来通り警告後に受信を続ける。容量 1 のチャネルに 2 件送り、両方の挙動を単体試験した。フロントは切断後に再接続し、接続確立時に表示中のタイムラインと通知の先頭ページを再取得する。過去ページ、未読件数、全イベントの再送は対象外。再取得中の新着との競合や、REST が失敗した場合の自動回復は保証しない。
- 過去のリモート投稿は読み取り用レプリカで `psql -X -v ON_ERROR_STOP=1 -f scripts/audit_remote_public.sql` を実行して候補数を調べる。隔離 DB で実行し候補は 0 件。本番は未調査。集計の各列には重複があり、元の to / cc を復元できない場合は公開範囲を断定できない。本文の抽出、再配信、データ変更は行わない。
- RustSec の修正版下限は crypto-bigint 0.7.6、curve25519-dalek 5.1.0、rsa 0.10.0。既存の elliptic-curve、ed25519-dalek、jsonwebtoken 等の依存制約をまたぐため、HTTP 署名、JWT、Web Push の移行と互換試験が必要。今回この 3 件は未更新。
- フロントの `cargo build --locked --release --target wasm32-unknown-unknown -p frontend` は成功。frontend.wasm は 8,848,885 バイト、wasm-bindgen --target web 後の frontend_bg.wasm は 19,583,077 バイト。いずれも圧縮前。Trunk の配布物サイズとは異なる。

### 再現用スクリプト

連合を無効化し、登録を許可した使い捨てのローカルサーバー（127.0.0.1:17303）だけで実行する。各試験でアカウントと公開投稿が残る。

- `python3 scripts/stream_load.py`（websockets 16）。開発ビルドで同一アカウントを 50 接続ずつ計 1,000 接続し、公開投稿 3 件を順に送信。毎回全接続で投稿 ID が一致。POST 開始から受信までの p50 / p95 / 最大値（ms）は順に 331 / 435 / 443、171 / 265 / 272、197 / 293 / 300。単一ホストの短時間試験で、多数の利用者や継続負荷に対する上限は未測定。
- `node scripts/stream_reconnect.cjs <wasm-bindgen出力ディレクトリ>`（Playwright、/usr/bin/chromium）。テスト用 HTML でリリース版 WASM を読み込み、実 API に対して切断中に投稿。再接続時のグローバルタイムライン再取得と投稿の表示を確認。ブラウザでは切断を直接発生させ、Lagged 判定は Rust 側で別に検証。登録画面、通知画面、外部 ActivityPub サーバーはこの試験に含まない。

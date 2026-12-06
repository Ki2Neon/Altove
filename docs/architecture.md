# Altove 設計方針・アーキテクチャ

Altove は Windows 向けのエクスプローラー代替。フォルダ移動・一覧・検索の応答性を最優先とし、その次に CPU・メモリ消費と依存の少なさを重視する。並列化は応答時間または処理量の改善を測定できる箇所に使う。

現状は Rust 2024 の単一バイナリと GPUI 0.2.2 の依存追加まで。以下は実装方針。初期の検証対象は Windows 11 x64、MSVC、標準ユーザー権限とする。[Cargo.toml](../Cargo.toml) · [現在のエントリーポイント](../src/main.rs)

## 1. 設計原則

- **UI を待たせない。** GPUI のメインスレッドは入力・描画・軽い状態更新を担当。ファイル I/O、ソート、検索、画像処理、永続化はワーカーへ渡す。固定行高と高さ制約を設け、`uniform_list` で表示範囲の行だけを描画する。[GPUI uniform_list](https://docs.rs/gpui/0.2.2/gpui/fn.uniform_list.html)
- **必要な情報から取得する。** 初回一覧は名前と種別を優先し、追加メタデータ・アイコン・サムネイルは表示範囲や明示要求に応じて取得。バッチの所有権を渡し、共有する行や索引は `Arc` を使って複製を抑える。
- **並列数と待ち行列を制限する。** ブロッキング I/O、CPU 処理、Shell 操作を別枠にする。I/O は全体とボリュームの両方で制限し、一覧表示用の枠を予約する。再帰走査とサムネイル処理はバッチ境界で前景操作に枠を譲る。
- **表示は OS の状態から復元できるようにする。** 一覧の正本は実ディレクトリ。検索索引は選択ルートから再構築できる派生データ。通常権限で確認できる範囲を索引化し、走査不能・未接続の範囲は状態として扱う。

## 2. 構成と所有権

```mermaid
flowchart LR
    UI["GPUI · 入力と仮想リスト"] -->|要求| App["Application Core · 優先度と世代"]
    App -->|結果・進捗| UI
    App --> Browse["一覧 I/O ワーカー"]
    App --> Scan["再帰走査ワーカー"]
    App --> Search["検索 CPU ワーカー"]
    App --> Shell["Shell 操作 STA"]
    App --> Thumb["サムネイルワーカー"]
    Browse -->|一覧バッチ| App
    Search -->|上位結果| App
    Thumb -->|画像| App
    Shell -->|影響範囲の無効化| App
    Watch["変更監視"] -->|変更・再走査要求| App
    Scan -->|走査バッチ| Writer["索引の単一 Writer"]
    App -->|差分と無効化| Writer
    Writer -->|索引とカーソルを確定| DB["redb · 永続索引"]
    Writer -->|公開| Snapshot["メモリ内の不変 Snapshot"]
    Snapshot -->|読み取り| Search
```

初期は単一プロセス・単一 Cargo パッケージ。図は段階導入後の論理構成。各モジュールは必要になった段階で作る。

- `main` はアプリとサービスの組み立て。`ui` が GPUI エンティティと画面状態を所有し、`app` が要求受付、処理枠、キャンセル、結果の配送を所有する。
- `core` はパス・一覧・検索結果のデータ型とサービス境界。`fs` は列挙と再走査、`platform::windows` は Win32・COM 境界、`search` と `index` は検索と索引更新を担当する。
- 依存方向は `ui → app → core / 各サービス`。ワーカーは `Send` なデータを返し、GPUI エンティティや COM インターフェースは所有スレッド内で扱う。UI は GPUI の前景タスクで受信し、一度の反映量を件数と時間で制限する。[GPUI AsyncApp](https://docs.rs/gpui/0.2.2/gpui/struct.AsyncApp.html) · [COM スレッドモデル](https://learn.microsoft.com/en-us/windows/win32/com/processes--threads--and-apartments)

## 3. スケジューリングとキャンセル

| 優先度 | 処理 | 実行枠・飽和時の扱い |
|---|---|---|
| P0 | 描画・入力 | GPUI メインスレッド。キュー送受信でブロックしない |
| P1 | フォルダ移動・一覧 | 前景 I/O 予約枠。ビューごとに最新の要求へ集約 |
| P2 | 入力中の検索 | CPU 枠。最新クエリを優先し、古い作業を次のバッチ境界で終了 |
| P3 | コピー・移動・削除 | 専用 Shell スレッド。受付上限を超えた要求は未受付を通知し、受付済みの完了状態は保持 |
| P4 | 表示範囲のサムネイル | 有界 I/O・CPU 枠。画面外になった待機ジョブを取り消す |
| P5 | 先読み | 余剰枠のみ使用。飽和時は破棄 |
| P6 | 索引走査・永続化 | 前景と別の枠で小バッチ実行。長時間の競合でも保守処理に少量ずつ実行機会を与える |

- 要求と結果は `flume` の有界チャネルを使う。UI の送信は `try_send`、受信待ちは `recv_async` を使う。最新の一覧・検索要求はビュー単位で保持し、起床通知を集約する。差分結果が飽和で失われる場合は再取得を要求する。操作進捗の中間値は集約し、完了・部分失敗・中断はジョブ単位で保持する。[flume bounded](https://docs.rs/flume/latest/flume/fn.bounded.html) · [非同期受信](https://docs.rs/flume/latest/flume/struct.Receiver.html#method.recv_async)
- 一覧結果はビュー ID と一覧要求の世代、検索結果はさらにクエリの世代を照合してから適用する。移動・再読込・閉じる操作で旧世代を無効にする。検索は開始時に索引版を一つ取得して終了まで使い、新版公開時の再検索は集約する。
- ワーカーは次の I/O 開始前・バッチ境界でキャンセルを確認する。同期 OS 呼び出しの完了前でも UI は旧結果を無効にできる。走査はまずボリューム当たり 1 並列から始め、ネットワーク I/O はローカルと別枠にする。CPU の作業枠も有界とし、並列数は測定で調整する。

## 4. ファイル一覧・監視・操作

- **一覧。** `std::fs::read_dir` をワーカーから呼び、読み出した行をバッチで返す。初回バッチは暫定表示とし、列挙完了後にワーカーで決定的な順序へ整列する。並べ替え後も選択・スクロールの基準を行 ID で復元する。列挙途中の失敗は部分結果として扱い、再走査では未確認項目を削除扱いにしない。[Rust read_dir](https://doc.rust-lang.org/std/fs/fn.read_dir.html)
- **パス。** OS に渡す値は `PathBuf`・`OsString` で保持。永続化はロスレスな Windows UTF-16。表示と検索の文字列は別途生成する。UNC・長いパス・大小文字・ハードリンクを扱い、再帰走査では既定で再解析ポイントを追跡しない。Shell が扱えないパスは項目別にエラーを返す。[Windows 文字列](https://doc.rust-lang.org/std/os/windows/ffi/index.html) · [Windows パス規則](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)
- **監視。** `notify` で表示フォルダと索引対象を監視する。初回列挙前に監視を開始し、列挙中に変更があれば再列挙する。通知は無効化の契機として集約し、欠落・改名の対応不明・受信飽和時は影響範囲を再走査する。監視対象自体の改名や切断時は親の監視・再登録で復帰し、通知を利用できない場所は手動更新または低頻度の再確認で補う。[notify の制約](https://docs.rs/notify/latest/notify/) · [ReadDirectoryChangesW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw)
- **ファイル操作。** `windows` の `IFileOperation` を、メッセージループを持つ専用 COM Single-Threaded Apartment（STA）で使う。コピー・移動・改名・ごみ箱への削除は Shell の競合・進捗処理に委ねる。ごみ箱を使えないときは失敗または明示確認を返す。実行結果と `GetAnyOperationsAborted`、項目別の結果を集計し、成功・部分成功・中断・失敗を区別する。完了後は影響を受けたフォルダを読み直す。[IFileOperation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifileoperation) · [中断の確認](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-getanyoperationsaborted)

## 5. 検索と索引

### 検索とデータ型

- 初期検索は表示フォルダのファイル名が対象。選択されたルートの再帰索引が利用可能になれば、同じ検索サービスで対象を拡張する。検索はメモリ内データを読み、結果を上位 K 件に制限する。途中結果はその時点の上位 K 件として置き換える。対話検索中にディスクや DB を参照しない。
- 完全一致・部分一致の初期実装は標準の文字列比較。曖昧検索は専用 CPU 枠で `nucleo-matcher` を使い、不変スナップショットを小バッチで処理して上位 K 件へ集約する。比較用の名前はあらかじめ生成し、検索キーの正規化はクエリにも適用する。高水準の `nucleo` は候補のライフサイクルと内蔵プールを活かせる場合に比較する。[nucleo-matcher](https://docs.rs/nucleo-matcher/latest/nucleo_matcher/) · [nucleo](https://docs.rs/nucleo/latest/nucleo/struct.Nucleo.html)
- 索引の行はルート内のディレクトリエントリ単位。親 ID・元の名前・種別を持ち、絶対パスは必要時に親をたどって生成する。`VolumeId + FileId` は同一ファイルの関連付けに使う。複数のハードリンクは個別の行として保持する。[Windows File ID の制約](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/ns-fileapi-by_handle_file_information)

### 更新と永続化

- 単一 Writer が走査結果と確認済みの差分を適用する。再走査中に変更された範囲は次の再照合対象に残す。索引を分割し、更新された部分を差し替えた `Arc` の不変スナップショットを公開する。既存の検索は取得済みの版を読み続ける。公開頻度と検索タスクの滞留を制限し、旧版の保持によるピークメモリを測る。
- 永続化導入後は、ユーザー単位で索引を保存する。索引差分と対応する再開情報を `redb` の同じ書き込みトランザクションで確定し、その後に公開する。通常監視の対象は、終了中の変更を起動時の再走査で照合する。確定失敗時は直近の整合版を保持し、対象ルートを再照合する。スキーマ不一致・破損は再構築で復旧し、索引なしでも一覧表示を利用可能にする。[redb Database](https://docs.rs/redb/latest/redb/struct.Database.html)

### 走査バックエンド

| 条件 | 初期列挙 | 更新と復旧 |
|---|---|---|
| 標準経路・非 NTFS・UNC | 標準権限の再帰 `read_dir`。並列走査が有効な環境で `jwalk` を比較 | 監視と範囲指定の再走査。切断・アクセス拒否は未確認扱い |
| NTFS 高速化が利用可能 | 明示的に有効化したローカル NTFS で `FSCTL_ENUM_USN_DATA` を使い Master File Table（MFT）のレコードを列挙 | Update Sequence Number（USN）変更履歴を再生。権限不足・無効・巻き戻り・履歴欠落時は標準経路で範囲を再構築 |

NTFS 高速化では、初期列挙前に `JournalId` と `NextUsn` を取得し、列挙後にその時点から変更を再生する。MFT 列挙位置と変更履歴の再開位置は別管理。再開時は Journal ID が一致し、保存 USN が `max(FirstUsn, LowestValidUsn)..=NextUsn` 内にあることを確認する。アクセス可能性とハードリンクの列挙結果は通常権限の標準経路と照合し、確認できない範囲は標準経路に戻す。ボリュームアクセスは既存権限で試み、変更履歴は読取専用で扱う。[MFT 列挙](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_enum_usn_data) · [Journal ID](https://learn.microsoft.com/en-us/windows/win32/fileio/using-the-change-journal-identifier) · [USN の範囲](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-usn_journal_data_v0)

## 6. 実装順と依存

| 段階 | 利用できる機能 | 採用・比較する依存 |
|---|---|---|
| 1. ブラウズ | GPUI ウィンドウ、フォルダ移動、仮想一覧、再読込 | 既存 `gpui`、標準ライブラリ、UI 接続に `flume` |
| 2. 日常操作 | 自動更新、コピー・移動・改名・ごみ箱、現在フォルダ内の名前検索 | `notify`、必要な Win32 機能に絞った `windows`、曖昧検索に `nucleo-matcher` |
| 3. 索引検索 | 選択ルートを再帰走査し、メモリ検索。起動間で索引を再利用 | 標準走査と `redb`。並列再帰走査は `jwalk` の専用枠を比較 |
| 4. 計測後の拡張 | NTFS の初期走査・差分同期、高速なアイコンとサムネイル | `windows` を拡張。画像処理に `image`・`fast_image_resize`、有界キャッシュに `quick_cache` を比較 |

部分一致や CPU 処理がボトルネックなら `memchr`・`rayon`、スナップショット取得の競合には `arc-swap` を比較する。パスの重複が支配的なら文字列共有を試す。全文検索・専用非同期ランタイム・メモリマッピング・追加シリアライズ形式は機能要件と基準計測が揃った段階で判断する。[jwalk](https://docs.rs/jwalk/latest/jwalk/) · [ArcSwap](https://docs.rs/arc-swap/latest/arc_swap/type.ArcSwap.html)

## 7. 検証計画

Windows 11 x64 の Release ビルドを標準ユーザーで測る。基準機の CPU・RAM・SSD・OS 版、データ生成条件を記録し、ウォームとコールドを別集計する。アプリ計測と Windows Performance Recorder のイベントを突き合わせ、時間・CPU・Private Bytes・キュー深さ・ワーカーの同時実行数を記録する。目標値は初回計測で見直す暫定値。[Windows Performance Recorder](https://learn.microsoft.com/en-us/windows-hardware/test/wpt/windows-performance-recorder)

| シナリオ | 暫定受入基準 |
|---|---|
| ローカル NTFS SSD、10,000 項目のフォルダへ移動（ウォーム） | 初回バッチ描画 p95 150 ms 以下、全件整列 p95 700 ms 以下 |
| メモリ索引 100,000 項目、入力から上位 100 件の描画 | p95 150 ms 以下 |
| コピー・索引走査中に一覧をスクロール、60 Hz | UI のフレーム処理時間 p95 16.7 ms 以下 |
| フォルダ移動・再読込・検索入力を連打し、キューを飽和させる | 旧世代の誤適用 0 件、受付済み操作の完了結果欠落 0 件、キュー深さは設定上限内 |
| 100 万項目の索引を維持し、差分更新しながら検索 | 索引の定常 Private Bytes 増分 256 MiB 以下。差分公開時のピークも記録 |

回帰確認は、列挙途中の削除・アクセス拒否、切断した UNC でのローカル一覧、再解析ポイントの循環、同名やハードリンク、監視欠落、USN の更新・履歴欠落、DB 確定前後の終了、Shell の部分成功・中断を含める。各ケースで一覧が復旧し、未完了データを成功や削除として確定しないことを確認する。

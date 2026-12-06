# Altove 設計方針・アーキテクチャ

Altove は Windows 向けのエクスプローラー代替。フォルダ移動・一覧・検索の応答性を最優先とし、その次に CPU・メモリ消費と依存の少なさを重視する。並列化は応答時間または処理量の改善を測定できる箇所に使う。

Rust 2024 と GPUI 0.2.2 を使用する。初期の検証対象は Windows 11 x64、MSVC、標準ユーザー権限とする。[Cargo.toml](../Cargo.toml) · [エントリーポイント](../src/main.rs)

## 1. 設計原則

- **UI を待たせない。** GPUI のメインスレッドは入力・描画・軽い状態更新を担当。ファイル I/O、ソート、検索、画像処理はワーカーへ渡す。固定行高と高さ制約を設け、`uniform_list` で表示範囲の行だけを描画する。[GPUI uniform_list](https://docs.rs/gpui/0.2.2/gpui/fn.uniform_list.html)
- **必要な情報から取得する。** 初回一覧は名前と種別を優先し、追加メタデータ・アイコン・サムネイルは表示範囲や明示要求に応じて取得。表示と検索で一覧の項目を `Arc` で共有する。
- **並列数と待ち行列を制限する。** ブロッキング I/O、CPU 処理、Shell 操作を別枠にする。I/O は全体とボリュームの両方で制限し、一覧表示用の枠を予約する。サムネイル処理はバッチ境界で前景操作に枠を譲る。
- **表示は OS の状態から復元できるようにする。** 一覧の正本は実ディレクトリ。変更通知や明示的な再読込を契機に、通常権限で一覧を読み直す。

## 2. 構成と所有権

```mermaid
flowchart LR
    UI["GPUI · 入力と仮想リスト"] -->|要求| App["Application Core · 優先度と世代"]
    App -->|結果・進捗| UI
    App --> Browse["一覧 I/O ワーカー"]
    App -->|一覧・範囲・検索語| Search["名前検索ワーカー"]
    App --> Shell["Shell 操作 STA"]
    App --> Thumb["Shell 列挙・アイコン・プレビュー"]
    App --> Menu["Windows メニュー用ヘルパープロセス"]
    App --> Prefs["設定の保存ワーカー"]
    Browse -->|一覧バッチ| App
    Search -->|上位結果| App
    Thumb -->|画像| App
    Shell -->|影響範囲の無効化| App
    Watch["変更監視"] -->|変更・再読込要求| App
```

- `ui` はウィンドウ、タブ、履歴、要求世代を所有する。タブの複製・移動では履歴、検索語、選択、スクロール位置を引き継ぐ。同じログオンとデスクトップの追加起動はローカル名前付きパイプで初回プロセスに渡し、共通の設定とタブ移動を使う新しいウィンドウを開く。`browser` はファイルシステム一覧と監視、`search` は名前検索、`shell` はファイル操作を担当する。
- `presentation` は Windows Shell の仮想フォルダー、既知のフォルダー、システムアイコン、詳細、プレビューを扱う。仮想項目には Windows Shell の項目 ID を持たせ、ファイルシステム上の項目とは別の ID で選択を管理する。
- 右クリックの既定は、タブの状態から直ちに描画するテーマ連動の Altove メニュー。設定の「操作」で Windows クラシックまたは Altove＋Windows に切り替えられる。Altove＋Windows は Altove の項目を即時表示し、再構築できるクラシック項目を後から追記する。動的サブメニューは展開時に取得する。Windows の元のメニューと Shift＋右クリックから OS のクラシックメニューを開ける。
- `native_menu` は事前起動したヘルパーを全ウィンドウで1つ共有し、使用後に補充する。Shell 拡張はヘルパーごとに選択範囲の項目から読み込み、タブ、一覧、検索語、選択が有効な場合に Altove からの確認を受けてコマンドを実行する。クリップボードなど継続してプロセスを必要とする操作は専用 Shell スレッドへ戻す。
- ワーカーは `Send` なデータを返し、GPUI エンティティや COM インターフェースは所有スレッド内で扱う。UI は GPUI の前景タスクで結果を受信し、一度の反映量を件数と時間で制限する。[GPUI AsyncApp](https://docs.rs/gpui/0.2.2/gpui/struct.AsyncApp.html) · [COM スレッドモデル](https://learn.microsoft.com/en-us/windows/win32/com/processes--threads--and-apartments)

## 3. スケジューリングとキャンセル

| 優先度 | 処理 | 実行枠・飽和時の扱い |
|---|---|---|
| P0 | 描画・入力 | GPUI メインスレッド。キュー送受信でブロックしない |
| P1 | フォルダ移動・一覧 | 前景 I/O 予約枠。ビューごとに最新の要求へ集約 |
| P2 | 入力中の検索 | CPU 枠。最新クエリを優先し、古い作業を次のバッチ境界で終了 |
| P3 | コピー・移動・削除 | 専用 Shell スレッド。受付上限を超えた要求は未受付を通知し、受付済みの完了状態は保持 |
| P4 | 表示範囲のサムネイル | 有界 I/O・CPU 枠。画面外になった待機ジョブを取り消す |
| P5 | 先読み | 余剰枠のみ使用。飽和時は破棄 |

- 要求と結果は `flume` の有界チャネルを使う。UI の送信は `try_send`、受信待ちは `recv_async` を使う。最新の一覧・検索要求はビュー単位で保持し、起床通知を集約する。差分結果が飽和で失われる場合は再取得を要求する。操作進捗の中間値は集約し、完了・部分失敗・中断はジョブ単位で保持する。[flume bounded](https://docs.rs/flume/latest/flume/fn.bounded.html) · [非同期受信](https://docs.rs/flume/latest/flume/struct.Receiver.html#method.recv_async)
- 一覧結果はビュー ID と一覧要求の世代、検索結果はさらにクエリの世代を照合してから適用する。移動・再読込・閉じる操作で旧世代を無効にする。
- ワーカーは次の I/O 開始前・バッチ境界でキャンセルを確認する。同期 OS 呼び出しの完了前でも UI は旧結果を無効にできる。ネットワーク I/O はローカルと別枠にする。CPU の作業枠も有界とし、並列数は測定で調整する。

## 4. ファイル一覧・監視・操作

- **一覧。** `std::fs::read_dir` をワーカーから呼び、読み出した行をバッチで返す。初回バッチは暫定表示とし、列挙完了後にワーカーで決定的な順序へ整列する。項目 ID で選択を復元し、スクロール位置はタブごとに保持する。列挙途中の失敗は部分結果として扱う。[Rust read_dir](https://doc.rust-lang.org/std/fs/fn.read_dir.html)
- **パス。** OS に渡す値は `PathBuf`・`OsString` で保持。表示と検索の文字列は別途生成する。UNC・長いパス・大小文字・ハードリンクを扱う。Shell が扱えないパスは項目別にエラーを返す。[Windows 文字列](https://doc.rust-lang.org/std/os/windows/ffi/index.html) · [Windows パス規則](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)
- **パス補完。** アドレス欄の入力済み親フォルダー直下からフォルダー候補を取得する。ローカルとネットワークの列挙を分け、入力・ビューの要求世代とフォーカスを確認して候補を表示する。
- **監視。** `notify` で表示フォルダとその親を監視する。監視登録後に再読込し、最初の列挙と登録の間に発生した変更を反映する。通知はタブ単位で集約し、欠落や監視エラーがあれば一覧を読み直す。対象の作成・削除・改名を親の監視で検知したら、監視を再登録する。通知を利用できない場所は手動で再読込する。[notify の制約](https://docs.rs/notify/latest/notify/) · [ReadDirectoryChangesW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw)
- **ファイル操作。** `windows` の `IFileOperation` を、メッセージループを持つ専用 COM Single-Threaded Apartment（STA）で使う。コピー・移動・改名・ごみ箱への削除は Shell の競合・進捗処理に委ねる。ごみ箱を使えないときは失敗または明示確認を返す。実行結果と `GetAnyOperationsAborted`、項目別の結果を集計し、成功・部分成功・中断・失敗を区別する。完了後は影響を受けたフォルダを読み直す。[IFileOperation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifileoperation) · [中断の確認](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-getanyoperationsaborted)

## 5. 名前検索

- 現在のフォルダーでは一覧のスナップショットを `Arc` で検索ワーカーと共有する。「配下」を選ぶと現在のフォルダーを起点に名前を検索し、再解析ポイントの下を走査対象から外す。どちらも上位100件を表示する。
- 配下の検索はローカルとネットワークで処理枠を分ける。一覧の再読込、検索語・範囲の変更、タブ移動で旧要求を失効させる。検索結果を永続化する設定や索引データベースを設けない。
- 完全一致、部分一致、曖昧一致の順に優先する。完全一致と部分一致は大文字・小文字を区別せず、曖昧一致は `nucleo-matcher` で評価する。[nucleo-matcher](https://docs.rs/nucleo-matcher/latest/nucleo_matcher/)

## 6. 表示と設定

- ホーム・PC・ネットワーク・ごみ箱に加え、サイドバーに編集可能なクイックアクセスと、接続中の記憶デバイスの一覧を表示する。旧ピン留めはクイックアクセスに移行する。ホームは同じショートカットを参照する。記憶デバイスはドライブのルートまたは Shell 項目として開く。
- 詳細、一覧、4サイズのアイコン、並べて表示、コンテンツで表示行を仮想化する。列幅・順序・表示の有無、並べ替え、グループ化、行の密度は表示設定に保持する。列見出しと行は横位置を共有し、ホイール入力は一度に一方向へ反映する。縦・横のスクロールバーは各方向に表示範囲を超える内容があるとき表示する。
- Windows Shell のアイコン・サムネイルは表示範囲から取得して有界キャッシュに置く。アプリの操作アイコンと、Shell アイコンを取得できない場合の代替表示には Material Symbols Outlined を使う。選択したファイルの画像、テキスト、PDF は詳細領域でプレビューできる。[Material Symbols ライセンス](material-symbols-LICENSE.txt)
- `prefs` は `%LOCALAPPDATA%\Altove\settings.json` のバージョン付き設定を全ウィンドウで共有し、バックグラウンドでファイルを置換する。クイックアクセス、最近使った項目、フォルダー別の表示設定はロスレス UTF-16 のパスを保持する。表示設定にはフォント、狭い範囲での縮小と代替表示、操作項目ごとの表示方法、ペイン寸法、ホイール補間を保存する。テーマはシステム設定または内蔵の配色から選び、Windows のコントラスト設定を優先する。
- Altove 内でのドラッグは既定でコピーし、Shift 付きで移動する。Explorer へは Alt を押してドラッグを開始する。Explorer からのドロップはコピーを使い、切り取り貼り付けでも相互に移動できる。[Windows Shell のデータ転送](https://learn.microsoft.com/en-us/windows/win32/shell/datascenarios)

## 7. 依存

| 段階 | 利用できる機能 | 採用・比較する依存 |
|---|---|---|
| 1. ブラウズ | GPUI ウィンドウ、フォルダ移動、仮想一覧、再読込 | 既存 `gpui`、標準ライブラリ、UI 接続に `flume` |
| 2. 日常操作 | 自動更新、コピー・移動・改名・ごみ箱、現在フォルダ内の名前検索 | `notify`、必要な Win32 機能に絞った `windows`、曖昧検索に `nucleo-matcher` |
| 3. 表示と Windows 連携 | システムアイコン、サムネイル、プレビュー、クラシックメニュー、設定 | Shell、Windows Imaging Component、Windows.Data.Pdf、`image`、`serde_json` |

部分一致や CPU 処理がボトルネックなら `memchr`・`rayon` を比較する。パスの重複が支配的なら文字列共有を試す。

## 8. 検証計画

日常の変更では変更箇所と直接影響する境界をバックグラウンドで検証する。全体テストの実行条件は [AGENTS.md](../AGENTS.md) を参照。

Windows 11 x64 の Release ビルドを標準ユーザーで測る。基準機の CPU・RAM・SSD・OS 版、データ生成条件を記録し、ウォームとコールドを別集計する。アプリ計測と Windows Performance Recorder のイベントを突き合わせ、時間・CPU・Private Bytes・キュー深さ・ワーカーの同時実行数を記録する。目標値は初回計測で見直す暫定値。[Windows Performance Recorder](https://learn.microsoft.com/en-us/windows-hardware/test/wpt/windows-performance-recorder)

| シナリオ | 暫定受入基準 |
|---|---|
| ローカル NTFS SSD、10,000 項目のフォルダへ移動（ウォーム） | 初回バッチ描画 p95 150 ms 以下、全件整列 p95 700 ms 以下 |
| ファイルコピー中に一覧をスクロール、60 Hz | UI のフレーム処理時間 p95 16.7 ms 以下 |
| フォルダ移動・再読込・検索入力を連打し、キューを飽和させる | 旧世代の誤適用 0 件、受付済み操作の完了結果欠落 0 件、キュー深さは設定上限内 |

回帰確認は、一覧のスクロール、列挙途中の削除・アクセス拒否、切断した UNC でのローカル一覧、同名やハードリンク、監視欠落、検索の優先順位と上限、Shell の部分成功・中断を含める。

### 2026-12-06 のバックグラウンド検証

- Windows 11 Home x64 ビルド 26200、Ryzen 7 7800X3D、RAM 32 GiB、WD_BLACK SN850X。Release を非表示の Windows デスクトップで起動し、ローカルの一時フォルダー直下12,002件を計測。
- 初回128件の受信は 5.365 ms、全件整列後の受信は 39.486 ms。現在のフォルダー内の検索は 0.881 ms、配下を含む検索は 9.194 ms。全件受信時のプロセス全体の Private Bytes は約 119.9 MiB。
- 数値は一覧または検索要求から GPUI がワーカー結果を受信するまでの単発値。描画完了時間、p95、コールドとウォームの比較は未計測。
- 引数なしのホーム起動、引数付きの一覧、ホイールでのスクロール、検索範囲別の件数、タブの追加・切り替え・閉じる操作、最終フォルダーの永続化を確認。Explorer との相互操作、ウィンドウ間のドラッグ、切断した UNC 実機、Shell 拡張と設定画面のキーボード操作は未検証。

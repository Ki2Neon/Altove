# Everything 検索比較

フォルダー列挙を使う Altove の比較手順は、通常検索を選べる v1.0.16 以前のソースと計測ビルドが対象。現行の8ビット MFT 転置索引は下の `-CompareMftPostings` で比較する。

Windows x64、PowerShell 7.4 以降、Everything x64 1.4.1 以降で実行する。標準のインストール先を使わない場合は `-EverythingExe` で実行ファイルを指定する。

```powershell
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -Rows 10000
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -Rows 100000 -Repetitions 40
```

合成データは件数ごとに再利用する。試行ごとに Altove の `LOCALAPPDATA` と Everything のフォルダー索引を `target/everything-bench` に分離する。Everything はコピーした実行ファイルを名前付きインスタンスとしてバックグラウンド起動し、対象フォルダーのファイル数を検証する。実行済みの既定インスタンスを比較に使う場合は `-InstalledIndex` を指定する。[名前付きインスタンス](https://www.voidtools.com/support/everything/multiple_instances/) · [Everything SDK](https://www.voidtools.com/support/everything/sdk/)

名前と相対パスを大文字小文字の区別なしで検索し、結果は最大 100 件。なし、1 件、100 件、1 文字、2 文字、日英混在、ファイル名・フォルダー名の完全一致と 10 件の相対パスを比較する。部分一致の条件は Altove で明示的に正規表現を使う。各試行で期待する相対パスの集合を検証する。

- `report.json` にウォームアップ後の p50・p95 と個々の Everything の計測値を記録する。Altove の個々の計測値は `altove.json` に記録する。
- Altove は検索要求から最初の表示用バッチと確定結果を受信するまでを計る。Everything は IPC 要求から応答受信までと、結果パスを復元するまでを計る。
- Altove の初回は、空のプロファイルから最初の検索結果が確定するまでを計る。Everything の初回は、分離インスタンスの起動から対象件数を応答できるまでを計る。既存インスタンスを使う場合は、対象件数を確認できるまでの待ち時間を記録する。
- `altove_cold_effective_cores` は初回の Altove プロセス CPU 時間を実時間で割った値。検索・索引ワーカー全体を含み、短い試行では Windows の CPU 時間の計測粒度の影響を受ける。
- 同一ビルドを再利用する場合は `-AltoveTestExe` に Release のテスト実行ファイルを渡す。各試行は実行ファイルを複製してから起動する。
- `ALTOVE_TEST_CATALOGUE_THREADS` と `ALTOVE_TEST_NAME_INDEX_THREADS` で、テスト実行ファイルのディレクトリ索引と候補索引のワーカー数を指定できる。同じ実行ファイルとデータで、各ワーカー数の計測順を入れ替えて比較する。
- `ALTOVE_TEST_DIR_BUFFER_KIB` は Windows の列挙バッファ（16、32、64、128、256 KiB）、`ALTOVE_TEST_DIR_SEQUENTIAL=1` はシーケンシャル読み取りのヒントを切り替える。いずれも計測時の指定。走査済みの範囲を変更通知でもう一度確認する場合との比較には `ALTOVE_TEST_REPLAY_VERIFIED_NOTIFICATIONS=1` を使う。
- `ALTOVE_TEST_TRACE_NAME_INDEX=1` で、ディレクトリの列挙・走査順の復元・行の複製の実時間とプロセス CPU 時間を `altove.stderr.log` に記録する。列挙に参加したワーカー数と、候補索引の構築時間も記録する。
- 比較スクリプトはテストプロセス内の索引メモリ上限を解除する。通常起動の既定値で比較する場合は `-UseDefaultIndexMemoryLimit` を指定する。

## 実機の C:\ ドライブを比較

```powershell
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -Repetitions 60 -Warmups 12 -IndexSettleSeconds 15
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -EverythingOnly -Repetitions 60
```

`-LiveCDrive` は実行中の Everything の既定インスタンスを使う。C:\ を検索し、C:\Windows 配下にある既知ファイルの名前完全一致・部分一致、パス完全一致・正規表現・末尾一致、0 件の検索を比較する。毎回、大小文字を区別せず結果パスの集合が一致することを検証する。レポートには一致件数と検索時間を記録する。`-IndexSettleSeconds` はウォームアップ後、最新の名前索引が利用可能になるまで待つ最大秒数。開始時に索引を使える状態だったかも記録する。`-EverythingOnly` は Everything の応答時間を測る。

```powershell
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -MetadataUpdates -Repetitions 60 -Warmups 12 -IndexSettleSeconds 15
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -MembershipUpdates -Repetitions 60 -Warmups 12 -IndexSettleSeconds 15
```

更新付きの試行は各エンジンのウォームアップ後に開始する。`-MetadataUpdates` は `target` 内に事前作成した 1 ファイルのサイズと更新時刻を変更する。`-MembershipUpdates` は `target` 内で専用ファイル 1 件の作成と削除を交互に行う。どちらも同じワーカーを 150 ms 間隔で動かし、6 クエリを 750 ms 以上の間隔で繰り返す。各クエリの時間は試行間の待機を除いて測る。レポートに更新種別と両エンジンの成功更新回数を記録する。

### ディスク索引を使う再起動を比較

```powershell
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -RestartCache
pwsh -NoProfile -File tests/perf/Compare-Everything.ps1 -LiveCDrive -RestartCache -RestartFirstCase path-suffix
```

ディスク索引の無効と有効を既定で各 5 回、順番を交互に測る。試行ごとに独立したプロファイルを用意し、1 番目のプロセスで `fsutil.exe` を検索して終了する。有効の場合は終了前に索引をディスクへ確定する。同じプロファイルで 2 番目のプロセスを起動し、最初の検索で名前またはパスを測る。`report.json` は初回の非空結果の出所、ディスク索引から届いた暫定結果、最終結果までの時間と Everything の IPC 時間を記録する。確定結果はすべて Everything と同じパス集合になることを検証する。ディスク索引の有無で確定結果の順序が一致することも検証する。`-RestartPairs` と `-RestartCacheGiB` で試行数と有効側の容量を変えられる。

```powershell
$prime = & tests/perf/Compare-Everything.ps1 -LiveCDrive -PrimeRestartCache | ConvertFrom-Json
& tests/ui/Run.ps1 -Scenario CDriveSearchRender -Parallel 1 -TimeoutSeconds 180 -Binary target/release/altove.exe
& tests/ui/Run.ps1 -Scenario CDriveSearchRender -Parallel 1 -TimeoutSeconds 180 -Binary target/release/altove.exe -SearchProfile $prime.prepared_profile -SearchDiskIndexGiB 4
```

`-PrimeRestartCache` は `fsutil.exe` の検索とディスク索引の確定だけを行い、`report.json` の `prepared_profile` にプロファイルを記録する。同じプロファイルを非表示デスクトップの `CDriveSearchRender` に渡すと、GUI 起動後の最初の `taskmgr.exe` 検索を測れる。比較では同じ 32 GiB のメモリ上限を使用する。`search-render-timing.json` は入力送信から全件を実際に描画した状態を確認するまでの時間を記録する。アプリ内部のフレーム通知は別欄に記録する。

実機の C:\ で GUI を 5 組比較した。入力開始から 10 件の確定結果を画像で確認するまでの中央値は、従来版 11.30 秒、ハンドル単位の列挙と保存索引を使う版 6.16 秒。先行表示は 11.30 秒から 0.97 秒になった。1 組では改修版の確定描画に 13.22 秒かかった。改修版の計測例では、初回のディレクトリ列挙に 4.99 秒、走査順の復元に 0.41 秒、行の複製に 0.16 秒かかり、その後に変更の再照合も発生した。

改修後の検索エンジンだけを使った別の 5 組では、ディスク索引の無効・有効で最初の結果の中央値は 5.62 秒・0.89 秒、確定は 5.62 秒・5.54 秒。各組で確定結果の順位が一致した。結果パスの集合は Everything とも一致した。

Ryzen 7 7800X3D（8 物理コア、16 論理プロセッサ）と WD_BLACK SN850X（NVMe、NTFS）の C:\ で、ディスク索引を無効にし、メモリ上限を解除して列挙設定を比較した。64 KiB でワーカー数を 16 から 8 にすると、4 試行ずつの中央値で列挙が 4.85 秒から 4.56 秒、結果確定が 5.55 秒から 5.26 秒、Altove のプロセス CPU 時間が 47.3 秒から 37.9 秒になった。16 KiB、256 KiB、シーケンシャル読み取りヒントも比較し、64 KiB と通常の読み取りを採用した。

4・6・8・12ワーカーも比較した。8と12の追加比較を順番を入れ替えて各3回行ったところ、結果確定の中央値は8ワーカーで5.36秒、12ワーカーで4.73秒だった。全試行で確定の10件と順位は一致した。同じ C:\ で約321万行の名前候補索引を構築した際の見積もりは、文字列キーをハッシュに切り替えたことで403 MBから315 MBになった。

旧版 `d3d6272` と12ワーカーの改修版を、同一の保存索引を毎回別のプロファイルへ複製して GUI で3組比較した。入力から10件の確定描画までの中央値は6.18秒から5.80秒、続けて別の検索を入力して9件を描画するまでは115 msから89 ms。最初の行が見えるまでの中央値は1.08秒から1.16秒だった。件数はそれぞれの描画画像で検証した。

旧版 `b8d226a` と、子パスの連結・通知の再照合・最初の候補の配信を改修した版を、同一の保存索引から C:\ の GUI で5組比較した。最初の描画は中央値で1.14秒から0.82秒に短縮した。初回の暫定表示は旧版で10件、改修版で1件だった。確定10件の描画は両方とも中央値5.68秒で、5組中3組で改修版が短く、各組で比較した時間差の中央値は49 msの短縮。続く9件の検索は85 msから76 msだった。

ディスク索引を無効にしてメモリ上限を解除したエンジン比較では、確定までの中央値が4.80秒から4.75秒になった。3組すべてで確定10件のパスと順位が一致した。初回のディレクトリ列挙は両版とも中央値4.05秒で、改修版の確定時間の約85%を占めた。

### 終了後も監視する検索索引

```powershell
& tests/perf/Compare-SearchWatchRestart.ps1 -Baseline target/previous/altove.exe -Candidate target/release/altove.exe
```

非表示デスクトップでファイル名の完全一致1件と部分一致8件を比較する。`-Fixture` に乱数名のデータを指定すると再利用できる。省略時は既存の比較用データを探し、新規に作る場合は `target/search-watch-fixture` に4,096件を生成する。同じデータで作った保存索引を `-SeedDatabase` に指定すると、各試行を同じ先行表示用索引から始められる。

既定では旧版と監視を継続する版を5組交互に測り、監視プロセスを停止した場合も個別に測る。`report.json` に最初と確定の描画時間、監視の引継ぎ、再列挙数、索引容量、監視プロセスのメモリを記録する。

通常終了時のDBクローズと、進行中の検索を中断しない通知の集約を加えた版を、同じ4,096件の乱数名と保存索引で3組比較した。DBを開く処理は0.77〜0.95 msだった。全6組の確定画像は旧版と一致した。

| C:\ の検索条件 | 最初の描画の中央値 | 確定描画の中央値 |
|---|---:|---:|
| 部分一致8件 | 755 ms → 98 ms | 6.03秒 → 2.81秒 |
| 完全一致1件 | 844 ms → 91 ms | 5.93秒 → 8.64秒 |

保存済み一覧の復元は部分一致で3回中2回、完全一致で3回すべて成功した。完全一致の最長は16.34秒で、索引復元の後に確定まで時間がかかった。監視を止めると全走査に戻り、部分一致が6.43秒、完全一致が6.42秒で確定した。

DBクローズと通知の集約を加える前の5組では、確定描画の中央値が部分一致で5.74秒から3.41秒、完全一致で5.66秒から3.41秒になった。両条件で5回すべて復元し、再列挙したフォルダー数の中央値は58件だった。先行描画の中央値は部分一致で686 msから786 ms、完全一致で822 msから771 msだった。

ドライブ直下の表示と同時に保存索引の復元を始める版を、標準権限の実機 C:\ で1組比較した。索引メモリの上限は解除し、再起動中も同じ監視プロセスを維持した。乱数名の途中24文字に一致する1件は入力から確定描画まで659 msから308 ms、該当なしは443 msから387 ms。両条件のパスと順位は一致した。保存索引を作る初回走査では、一致ありのアプリ内確定描画まで5.48秒だった。

### C:\ の測定例

Windows 11 の実機上で、Altove Release の索引メモリ上限を解除し、Everything 1.4.1.1028 の稼働中の索引と比較した。通常時、サイズ・日時の更新中、作成・削除中の各モードで、6 条件を各 24 回測定した。全試行で結果パスの集合が一致し、中央値・p95 ともに全条件で Altove が短かった。

| 通常時の検索条件 | Altove p95 (ms) | Everything p95 (ms) |
|---|---:|---:|
| 名前完全一致 | 0.22 | 48.31 |
| 名前部分一致 | 0.33 | 30.53 |
| パス完全一致 | 2.96 | 88.86 |
| 固定フォルダー配下のパス正規表現 | 10.05 | 91.51 |
| パス末尾一致 | 0.29 | 123.18 |
| 0 件 | 0.25 | 17.91 |

通常時の Altove 初回検索は索引の構築を含めて 14.26 秒。上表は構築後の検索要求から結果受信までを計測した。

ディレクトリ列挙と候補索引の並列化を更新した後、同じ 16 論理プロセッサの PC で、OS のファイルキャッシュが温まった状態から旧版と改修版を各 2 回比較した。索引のメモリ上限は解除した。Altove の初回結果確定は中央値で 14.02 秒から 9.87 秒、CPU 時間を実時間で割った値は 6.18 から 7.15 論理プロセッサ相当になった。改修版の行の複製段階では 13.92〜15.24 相当だった。作成・削除を加えた別の試行では、初回のディレクトリ列挙に 16 ワーカーすべてが参加した。各試行で 6 条件の結果パス集合が Everything と一致した。

### C:\ の並列化方式を比較

標準権限の Windows で、計測用機能を有効にした同一の Release バイナリを使う。各方式を非表示デスクトップで順に実行する。既定は検索条件ごとに11組で、組ごとに方式の順序を変える。`-Fixture` には `Compare-SearchWatchRestart.ps1` と共通の既存マニフェストを指定できる。

```powershell
cargo build --locked --release --features search-perf --target-dir target/search-perf-build
& ./tests/perf/Compare-ParallelSearch.ps1 -Binary ./target/search-perf-build/release/altove.exe -Fixture ./target/random-engine/fixture.json
```

- `clean` はディスク索引のない新規プロファイル、`restart` は監視プロセスを残した再起動、`warm` は同じアプリ内で入力を消して再検索。種索引を使う場合は `-Phases restart,warm -SeedDatabase <names-v2.redb>` を指定する。
- 再起動とウォーム検索をまとめて測るには `-GroupedRestart -Phases restart,warm` を指定する。組と方式ごとに索引を一度準備し、同じ監視プロセスが生きた状態で検索条件ごとにアプリを起動し直す。検索条件の順序は組ごとに回し、各条件の再起動直後と直後の再検索を測る。画面、標準エラーログ、計測結果は条件別に記録する。報告には索引準備・検索・監視の各プロセス ID が残る。初期索引なしの計測は `-Phases clean` で別に実行する。
- `-Modes` の既定は `baseline,catalogue,vectors`。両方の方式が基準を満たしたら `baseline,both` で併用を比較する。`-Cases` は `exact,partial,common,miss` から選ぶ。範囲を分ける場合は `-Pairs`、`-StartPair`、`-OutputRoot` を指定する。各呼び出しが指定場所の下に分離した結果とプロファイルを作る。
- `common` は `-CommonCharacter` の1文字を正規表現のリテラルとして照合し、名前の部分一致が多い条件を測る。
- `report.json` に入力送信開始から画像確認までの生測定値と最近順位法の p50・p95 を記録する。100件のケースは論理上の上位100件確定をアプリの通知で確認し、画像ではその時点に画面に入る行を確認する。0件のケースは空の確定画像と確定時間を記録する。
- 確定した全結果のパスと順位を同一バイナリのダイジェストで組ごとに比較する。ダイジェストの差や試行失敗も残す。`render_budget_met` は順位が一致し、その条件で先行・確定描画の p50 と p95 の悪化が5%以内だったことを示す。担当区間の p50 が10%以上短縮したことも採用に必要となる。
- `-DirectoryIoProfile` を指定すると、各ワーカーが走査するディレクトリの64件に1件を対象に I/O の呼び出しを計測する。列挙が完了した走査ごとに、サンプル数と間隔を `altove_perf search_catalogue_io_sample`、オープン・属性取得・読取・クローズの呼び出し回数と累積時間を `altove_perf search_catalogue_io` として試行ごとの `stderr.log` に残す。累積時間は待機を含む各呼び出しの経過時間を足し合わせた値で、並列実行では描画までの時間を超えることがある。CPU 時間は `altove_perf search_catalogue_cpu` で確認できる。
- リリース用ビルドでは `search-perf` を外す。OS のファイルキャッシュは親テストが共有する。`clean` は Altove のディスク索引の状態を指す。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -Binary ./target/search-perf-build/release/altove.exe -GroupedRestart -Phases restart,warm -OutputRoot target/parallel-search-restart
& ./tests/perf/Compare-ParallelSearch.ps1 -Binary ./target/search-perf-build/release/altove.exe -Modes baseline,catalogue -Phases clean -OutputRoot target/parallel-search-clean
& ./tests/perf/Compare-ParallelSearch.ps1 -Binary ./target/search-perf-build/release/altove.exe -DirectoryIoProfile -Modes baseline -Cases exact,miss -Phases clean -Pairs 1
```

`clean` だけを測る場合は保存索引を無効にする。初回列挙の順位と確定描画を、索引のない同じ条件で比較できる。独立した変更ディレクトリの再照合は `search::catalogue::tests::catalogue_directory_candidate_dirty_timing` を `--exact --ignored --nocapture` で実行すると比較できる。

標準権限・12ワーカーでの C:\ の2試行は、各約6,425フォルダーをサンプリングした。測定した Windows API の累積経過時間は、オープンが約65%、列挙結果の読取が約21%、クローズが約11%、属性照会が約3%だった。別の列挙実験では、NT API での絶対パス指定と親ハンドルからの相対指定が約4.05〜4.19秒で、属性照会を省いても同程度だった。相対指定では改名後も保持中のハンドルから移動先を読めるため、現在のパスとの再照合が必要になる。

別の標準権限の実機比較では、同じ名前列挙 API と12ワーカーで、C:\ の約41万フォルダーと322万件の名前を走査した。絶対パス指定は4.24〜4.28秒、親からの相対指定は4.03〜4.09秒、ファイル ID で開いて現在のパスを照合する方式は4.80〜4.82秒。パス集合、一致1件・不一致0件、アクセス拒否48件は全方式で一致した。ID 方式の実装への採用は見送った。時間は列挙単体。

C:\ の索引なし検索で `GetFileInformationByHandleEx` と `NtQueryDirectoryFileEx` を比較した。一致あり・該当なしと実行順を独立に切り替え、標準権限・メモリ上限解除の同一 Release ファイルで各方式8回ずつ計測した。全試行で結果と順序は一致した。全件確定の中央値は初回比較で5.46秒と5.32秒、終了条件を厳密にした版での再計測では5.32秒と5.49秒だった。通常検索は Win32 を使う。NT API の計測は `search-perf` ビルドで `ALTOVE_TEST_NT_DIRECTORY=1` を設定する。 [Windows のディレクトリ列挙](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfileex)

実機の11組では、再起動と再検索264試行、索引なし88試行の全組でパスと順位が一致した。同一の約322万件の保存索引で1文字の全候補を抽出する中央値は1,272 msから488 ms、独立した32フォルダーを再照合する中央値は3.58 msから1.90 msに短縮した。C:\ の初回列挙のみを測った中央値は4.23秒から4.18秒。再起動直後の完全一致の確定描画は現行2.61秒、列挙・照合案4.87秒、ベクトル案5.07秒で、両案とも描画時間の採用基準を満たさなかった。通常設定は現行方式を使う。

検索索引の固定長の行を40バイトに詰めた版を、実機 C:\ で標準権限・索引メモリ上限解除の Release ビルド同士で2組比較した。結果パスと順位は一致。索引なしの一致あり・該当なし各1試行で、確定描画時のプライベートメモリは77〜85 MiB減少し、確定描画は6.38秒から5.50秒、5.48秒から5.38秒だった。一致ありの最初の描画は約2.99秒で同等だった。再起動後は4試行でプライベートメモリが66〜107 MiB減少した。別試行ではフォルダー構成の変更で全行の順序を組み直し、確定描画に1.01秒かかった。

標準権限の実機 C:\ で、8,200件を含む既存の枝と同じ親の下に、乱数名のファイルを持つフォルダーを Altove の終了中に追加した。同じ監視プロセスと保存索引を引き継いだ再起動後、一致1件と不一致0件を各2組比較した。全件のパスと順位が一致し、確定描画は従来の0.87〜1.34秒から、追加された枝だけを列挙する方式で229〜312 msになった。これは索引メモリ上限解除時の結果。

### C:\ で MFT とフォルダー列挙を比較

`search-perf` を有効にした同じ Release バイナリを使う。計測だけを、すでに管理者権限で開いている PowerShell から実行する。

```powershell
cargo build --locked --release --features search-perf --target-dir target/search-perf-build
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMft -Binary ./target/search-perf-build/release/altove.exe
```

両方式に同じ乱数ファイル名を入力し、完全一致1件と該当なしを計測する。各試行で分離プロファイルを使い、Altove のディスク索引を無効にする。既定は2組で、組ごとに実行順を入れ替える。画面は非表示デスクトップで取得する。

フォルダー列挙側は、計測を起動したユーザーと同一の非昇格トークンで実行する。起動前に同一ユーザーと非昇格状態を検証できなければ、その試行は失敗する。

`report.json` には確定描画までの時間と全件のパス・順位のダイジェストが残る。MFT 試行は、レイアウト API が1件以上の名前を列挙して正常終了または中断したことをログで確認する。走査中の USN ジャーナルの状態も記録する。Windows のファイルキャッシュは試行間で共有される。

`-MftHardLink` を併用すると、乱数名の一致対象を別名のハードリンクにする。MFT が検証した別名のパスは、フォルダー列挙と MFT の確定結果で照合する。レポートには元ファイルと別名の両方のパスを記録する。

`-CompareMft -CompareMftFinal` を指定すると、乱数名を通常検索に入力して MFT による全件確定を比較する。通常の名前・パス検索は、空白で分けたすべての語を検索対象に含む項目を返す。入力の途中で実行された検索は計測対象から除外する。MFT の試行は、件数の合う `search_mft_final complete` が確定描画より先に記録された場合に集計する。`mft_final_at_most_1s` は、全組の確定結果がフォルダー列挙と一致し、MFT の各試行が入力から確定描画まで1秒以内だった場合に有効となる。フォルダー列挙へ戻った試行もパス・順位を照合し、`directory_fallback` として時間を別集計する。1秒を超えた試行、フォールバック、照合失敗があれば、レポートを書き出した後に失敗として終了する。

既定の試行では通常ユーザーから見える完全一致1件と不一致を比較する。MFT での確定上限は100件。上限超過、変更検知、期限超過は通常検索で確定する。アクセス権で除外したフォルダーの総数は、MFT で確定した試行では未計測と表示する。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMft -CompareMftFinal -Binary ./target/search-perf-build/release/altove.exe
```

`-CompareMftPrepared` も指定すると、MFT の準備が完了または利用不可と判定された後に入力を開始する。準備時間は `mft_prepare_ms` として記録し、入力から確定描画までの時間と分けて集計する。`ready` と件数の合う `search_mft_final prepared` を順に確認できた試行だけを、準備済み MFT の1秒判定に含める。ライブ MFT に戻った試行は `mft_live_fallback`、フォルダー列挙に戻った試行は `directory_fallback` として、順位の照合と時間を記録する。

低メモリ時の通常検索は `Compare-ParallelSearch.ps1` の `-Use180MiBIndexMemoryLimit -Modes baseline -Phases clean` で切り分ける。180 MiB の設定で各試行を空のプロファイルから開始し、初回描画と確定描画を別々に記録する。アプリと性能比較の既定は「制限なし」。

製品の8ビット転置経路は、現行版と v1.0.16 の両方を `search-perf` 付きで Release ビルドし、昇格済みの PowerShell で比較する。基準側は旧版を通常検索で起動する。非表示デスクトップで名前入力から確定描画までを計測し、再起動の試行では保存世代の復元マーカーを確認する。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMftPostings `
    -Binary ./target/search-perf-build/release/altove.exe `
    -BaselineBinary ../Altove-v1.0.16/target/search-perf-build/release/altove.exe
```

```powershell
cargo test --locked --release --features search-perf search::mft::postings::tests::compare_block_sizes_on_real_ntfs_records -- --exact --ignored --nocapture
```

この計測は読み取り可能な C ドライブの名前と実ファイル ID のサンプルから、128・256・512・1024件のブロックを比較する。ブロックの管理情報を含む容量、構築、展開、候補照合を記録する。ボリューム全域の MFT 取得や画面描画は専用の実機測定で確認する。

2026-12-10の通常権限の試行では、Cドライブ直下のランダム名2条件で確定結果と順位が旧版と一致した。180 MiB、索引なしの確定描画は一致ありが66.44秒から4.83秒、該当なしが69.52秒から5.55秒。制限なしで保存索引を照合して再利用した試行は再起動後0.33〜0.40秒、同一プロセスの再検索0.12〜0.14秒だった。読み取り可能なNTFSの98,282件では512件ブロックの容量が比較した4サイズで最小の0.616 B/登録だった。昇格MFT経路の描画時間は未測定。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMft -CompareMftFinal -CompareMftPrepared -Binary ./target/search-perf-build/release/altove.exe
```

`-MftReplay` を追加すると、準備済みになった後、入力前に計測専用フォルダーのファイルを移動・改名する。一致ありの試行では移動先の部分一致と新規の完全一致を返し、一致なしの試行では改名前の名前が消えたことを確認する。変更した親の再列挙、準備済み経路での確定、通常列挙とのパス・順位一致をすべて検証する。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMft -CompareMftFinal -CompareMftPrepared -MftReplay -Binary ./target/search-perf-build/release/altove.exe
```

準備済み MFT の計測ビルドでは、メモリ予算内で隣接する ASCII 文字対のビット集合を1行4バイトで持つ。候補だけを元の部分一致判定で照合する。Unicode を含む名前や絞り込みに向かない短い検索語も、元の名前と照合する。

`-MftMultiple` を追加すると、異なるフォルダーにある同名の完全一致2件、空白で区切られた部分一致1件、名前の途中に検索語が続けて含まれる部分一致1件を検索する。検索語の末尾だけが異なるファイルも置き、除外を件数で確認する。全4件のパスと順位はフォルダー列挙のダイジェストと比較する。`-MftHardLink` を併用した場合、同名の2件は同じファイル実体への別パスになる。準備済み MFT でも同じ条件を使える。

```powershell
& ./tests/perf/Compare-ParallelSearch.ps1 -CompareMft -CompareMftFinal -MftMultiple -MftHardLink -Binary ./target/search-perf-build/release/altove.exe
```

常駐索引を使える設定では、計測ログに `search_mft_resident_built`（構築時間、行数、バイト数）と `search_mft_resident_query`（候補探索時間、親ディレクトリの照合試行数）が残る。構築済みの通常索引を使える検索は MFT の候補探索を省く。`-CompareMft` は検索ごとにプロセスを起動し直す。実データの常駐索引候補は下の全件監査、検索間の再利用は `search::mft::warm::tests` で確認する。

### C:\ で MFT の検索結果を全件照合

上と同じ `search-perf` ビルドを使い、すでに管理者権限で開いている PowerShell から実行する。

```powershell
& ./tests/perf/Compare-MftInventory.ps1 -Binary ./target/search-perf-build/release/altove.exe
```

GUI を起動せず、乱数名のハードリンク1件と該当なしを、MFT の全件列挙と標準権限のフォルダー列挙で照合する。試行ごとの上限は既定で180秒。`target/mft-inventory` 配下の `report.json` に、実行ファイルの SHA-256、各方式の時間、件数、パス集合のダイジェストと判定が残る。一致の判定には、列挙完了、USN ジャーナルと監視の継続、検索範囲の安定性が必要になる。確認できない試行は判定保留になる。

`-CompareResident` を付けると、同じ条件で UTF-16 名と ID を連続配置した MFT 索引からも候補を検索する。両方式のパス集合を照合し、索引構築時間、索引サイズ、候補の照合時間を分けて記録する。候補の可視性とファイル ID は通常トークンで実際の親一覧から確認する。

`-CompareNamespace` を付けると、MFT の親ディレクトリ ID から候補のパスを復元する方式も照合する。索引構築時間、索引サイズ、ディレクトリ数、パスの復元から候補確認までの時間を記録する。両方のスイッチを指定すると、同じ乱数名を使って直接列挙、常駐索引、親 ID によるパス復元の3方式で結果のダイジェストを照合する。常駐索引と親 ID によるパス復元の試行では検索メモリの設定上限を解除する。

`-CompareParallel` は MFT の読み出しと複数ワーカーでのバッチ解析を組み合わせる方式を追加する。直接列挙と並列解析のそれぞれで、標準権限のフォルダー列挙と結果が一致することを検証し、両方式のダイジェストも照合する。MFT の読み出しと候補確認にかかった時間は `trials[].audit.mft_all_ms`、プロセス起動と標準権限の照合も含む全体の時間は `trials[].process_wall_ms` に記録する。各方式は別プロセスで順に動く。Windows のファイルキャッシュは試行間で共有される。

`-CompareRanges` は、NTFS のファイル参照番号を重複しない範囲に分け、複数ワーカーが別々のボリュームハンドルから同時に読み出す方式を追加する。範囲なしで列挙した名前の証跡と一致し、標準権限のフォルダー列挙とも結果が一致した場合だけ合格とする。`trials[].audit.ranges.scan_ms` は範囲列挙の時間、`reference_ms` は検証用の範囲なし列挙の時間。範囲列挙の速度比較には `scan_ms` を使う。GUI の全件確定時間は別途計測する。[ファイルレイアウトの範囲指定](https://learn.microsoft.com/ja-jp/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_query_file_layout_input)

```powershell
& ./tests/perf/Compare-MftInventory.ps1 -Binary ./target/search-perf-build/release/altove.exe -CompareResident -CompareNamespace
& ./tests/perf/Compare-MftInventory.ps1 -Binary ./target/search-perf-build/release/altove.exe -CompareParallel
& ./tests/perf/Compare-MftInventory.ps1 -Binary ./target/search-perf-build/release/altove.exe -CompareRanges
```

管理者権限のない環境でも、乱数名320万件を使ってメモリ内の初回一致、全候補の照合、不一致と、索引構築・使用量を測定できる。

```powershell
cargo test --locked --release --features search-perf search::mft::resident::tests::resident_random_names_hit_and_miss_profile -- --exact --ignored --nocapture
```

## 保存ページからの名前検索の実験

`search-perf` を有効にした Release ビルドで、索引を保存する最初のプロセスと再起動後の両方に `ALTOVE_TEST_CHECKPOINT_PROJECTION=1` を設定する。標準権限の非表示デスクトップで、NTFS ボリューム直下から単一語の名前検索を測る。設定を外した同じビルドを比較に使う。両方で最初の描画と確定描画までの時間、結果の順序付きパス、プロセスの使用メモリを記録する。

試験経路は保存ページを並列で照合し、一致した行だけを復元する。通常ファイル名だけが変わった場合は、拡張監視の親 ID を保存ページで解決し、現在の親一覧を標準権限で読み直す。再列挙で一致候補が見つかる場合や結果に同順位がある場合は通常検索で確定する。ディレクトリ名、属性、アクセス権の変更や監視欠落、ページ破損でも通常検索に戻る。 [拡張監視の親 ID](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-file_notify_extended_information)

`ALTOVE_PERF=1` の `search_checkpoint_projected` と `search_checkpoint_projection_leaf_parents` は試験経路の採用と再列挙した親の数を示す。`search_checkpoint_projection_declined` は通常検索へ移った理由を記録する。監視の拒否理由は `search_checkpoint_projection_leaf_watch_declined` にパスや ID を含めず記録する。試験中は先読みを止めるため、初回描画と確定描画は採用の有無を区別して測る。

実機の C:\ では、終了中に検索と無関係な改名、一致する名前への改名、ディレクトリの追加をそれぞれ行った。再起動後の確定結果と順序は従来経路と一致した。無関係な改名の診断試行でも、キャッシュ外の構造通知で試験経路を見送った。保存索引を無効にした独立試行では、一致ありで5.30秒、該当なしで5.51秒かかった。

## Windows での測定例

Ryzen 7 7800X3D（8 コア・16 論理プロセッサ）、NTFS、既定のメモリ上限を使った Altove Release と Everything 1.4.1.1028 の分離フォルダー索引。1 条件につき 60 回測定し、全試行で結果パスの集合が一致した。表の各範囲は 10 条件それぞれの p95 の最小値と最大値。

| ファイル数 | Altove p95 (ms) | Everything p95 (ms) |
|---:|---:|---:|
| 10,000 | 0.017–0.036 | 0.155–1.017 |
| 100,000 | 0.018–0.046 | 0.183–2.479 |
| 200,000 | 0.021–0.054 | 0.272–6.910 |

同一の 100,000 件で OS のファイルキャッシュが温まった状態から Altove の初回検索を測定した。ワーカー数ごとに 3 回測った中央値は、1 ワーカーで 139.49 ms、4 で 43.35 ms、8 で 30.48 ms、14 で 27.62 ms。

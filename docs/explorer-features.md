# Windows 11 エクスプローラー 基本機能チェックリスト

Windows 11 のデスクトップ版エクスプローラーを基準に、Altove で照合する機能を操作単位で整理した。チェック欄は実装・互換確認に使う。機能の有無や操作結果は Windows のビルド、設定、ファイルシステム、接続先、登録済みアプリによって変わる。開発の実装順は[設計方針・アーキテクチャ](architecture.md)を参照。

## 1. 起動・ウィンドウ・タブ

- [x] 追加起動で既存プロセスに新しいウィンドウを開き、全ウィンドウのタブを1つにまとめる。
- [x] タブを挿入位置へ並べ替え、ウィンドウ外へ切り離し、別の Altove ウィンドウへ移す。
- [x] スタート・タスクバーから起動する。MSI 版で「エクスプローラーの代わりに Altove で開く」をオンにすると、`Win+E` と Windows の通常フォルダーの「開く」から Altove を起動する。
- [x] 外部アプリから `altove.exe "<フォルダーのパス>"` で指定フォルダーを開く。`altove.exe --select "<項目の絶対パス>"` で親フォルダーを開き、一覧に表示される対象を選択する。
- [ ] 起動時の表示先をホームまたは PC に切り替える。対応環境では OneDrive も選ぶ。
- [ ] `Ctrl+N` で新規ウィンドウを開く。選択したフォルダーを別ウィンドウに開く。
- [ ] ウィンドウを移動、リサイズ、最小化、最大化、復元、閉じる。全画面表示を切り替える。
- [ ] `Ctrl+T` で新規タブを開く。選択したフォルダーを新しいタブに開く。
- [ ] クリック、`Ctrl+Tab`、`Ctrl+Shift+Tab`、数字キーのショートカットでタブを切り替える。
- [ ] タブごとの場所とナビゲーション履歴を維持し、ドラッグで並べ替える。
- [ ] `Ctrl+W` で現在のタブを閉じる。タブのメニューから他のタブ・右側のタブを閉じる。
- [ ] タブを複製する。対応ビルドではタブを別ウィンドウへ分離・移動する。
- [x] フォルダーを中クリックしてバックグラウンドタブで開く。タブを中クリックして閉じる。
- [x] 単独タブのドラッグでウィンドウを移動する。複数タブからドラッグして分離し、別ウィンドウのタブ行にドロップして統合する。
- [x] 複数タブのウィンドウで、元ウィンドウの一覧にタブをドロップして分離する。
- [ ] 設定が有効な場合、再サインイン時に前回のフォルダーウィンドウとタブを復元する。

起動先は Explorer の設定、タブの復元は Windows の更新とサインイン設定に依存する。[エクスプローラーの設定](https://learn.microsoft.com/en-us/windows/apps/develop/settings/settings-common#file-explorer-classic) · [ショートカット](https://support.microsoft.com/en-us/accessibility/windows/keyboard-shortcuts-in-windows) · [タブの分離と移動](https://support.microsoft.com/en-us/servicing/os/windows-11/2023/10/october-31-2023-kb5031455-os-builds-22621-2506-and-22631-2506-preview) · [タブの複製](https://support.microsoft.com/en-gb/servicing/os/windows-11/2024/07/july-25-2024-kb5040527-os-builds-22621-3958-and-22631-3958-preview) · [タブの復元](https://support.microsoft.com/en-us/servicing/os/windows-11/2025/01/january-28-2025-kb5050094-os-build-26100-3037-preview)

## 2. フォルダー移動・場所へのアクセス

### 現在地と履歴

- [x] 一覧のフォルダーを開き、一つ下の階層に移動する。
- [x] マウス側面ボタンで戻る・進むを操作する。
- [x] アドレス欄の直下フォルダー候補を曖昧一致で絞り、キーボードで選んで開く。
- [x] アドレス欄で相対パスの複数階層にまたがって候補を探す。ファイル候補から親フォルダーへ移動する。
- [ ] 戻る・進むで履歴を移動し、親フォルダーへ上がる。`Alt+←`、`Alt+→`、`Alt+↑` に対応。
- [ ] パンくずの各階層へ移動し、その階層の子フォルダーをメニューから開く。
- [ ] `Alt+D` または `Ctrl+L` でアドレス欄に移り、現在のパスを編集・コピーする。
- [ ] ローカルの絶対パスや UNC パス（例 `\\server\share`）を入力・貼り付けして移動する。
- [ ] アドレス欄で入力候補や履歴から場所を選ぶ。
- [ ] `F5` または更新ボタンで再読み込みする。作成・移動・削除などの外部変更を一覧へ反映する。
- [ ] 指定場所が消失・未接続・アクセス拒否の場合、理由が分かる表示を出し、戻る操作や再試行を行う。

### 左ペインとホーム

- [x] クイックアクセスのグループを開閉し、入れ子のショートカットからフォルダーへ移動する。
- [x] Altove のフォルダーとタブを右クリックまたはドラッグしてクイックアクセスに登録する。ファイルは登録対象から外す。
- [x] 設定の「場所と履歴」から、Altove のダイアログでクイックアクセスに追加するフォルダーを選ぶ。
- [x] ナビゲーションと一覧、一覧と右ペイン、詳細とプレビューの境界をドラッグし、寸法を保存する。
- [ ] ナビゲーションペインを表示・非表示にし、ツリーの枝を展開・折りたたみする。
- [ ] 現在地に対応するツリー項目を選択し、設定により現在のフォルダーまで展開する。
- [ ] ホームでクイックアクセス、最近使ったファイル、頻繁に使うフォルダーを開く。
- [ ] 任意のフォルダーをクイックアクセスへ固定・解除する。
- [ ] ホームにファイルをお気に入り登録・解除する。履歴の個別項目をホームから外す。
- [ ] おすすめが有効な環境で、おすすめのファイルを開く。
- [ ] デスクトップ、ドキュメント、ダウンロード、ピクチャ、ミュージック、ビデオの実際の保存先へ移動する。
- [ ] PC からローカルドライブ、リムーバブルメディア、割り当て済みネットワークドライブを開く。
- [ ] ネットワーク、ライブラリ、ごみ箱、クラウドなどのシェルの場所を、利用可能な環境で開く。

既知フォルダーは OneDrive や組織の設定で別の保存先を指す場合がある。ホームの内容と左ペインは設定と Windows の更新で変わる。[ホームとクイックアクセス](https://support.microsoft.com/en-us/windows/experience/fileexplorer/file-explorer-in-windows) · [ホームのおすすめ](https://support.microsoft.com/en-us/servicing/os/windows-11/2025/10/october-28-2025-kb5067036-os-builds-26200-7019-and-26100-7019-preview) · [既知フォルダーの識別子](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)

## 3. 一覧・並べ替え・プレビュー

### レイアウトと表示項目

- [x] 詳細列の挿入位置をドラッグ中に表示し、ドロップした列の順序を保存する。
- [ ] アイコンの特大・大・中・小を切り替える。リスト、詳細、並べて表示、コンテンツ表示を選ぶ。
- [ ] コンパクト表示で項目間の余白を切り替える。
- [x] 一覧上で `Ctrl+マウスホイール` を使って表示サイズ・形式を変更する。
- [ ] 名前、更新日時、種類、サイズを詳細列で表示する。
- [ ] 作成日時、拡張子、フォルダーの場所、属性、媒体固有のメタデータなどを列に追加・削除する。
- [x] 列を並べ替え、境界のドラッグで幅を調整する。ダブルクリックで内容に合う自動幅に戻す。幅とモードは再起動後も保持する。
- [x] 詳細の列見出しを右クリックし、表示する列を複数切り替える。
- [ ] 名前、日付、種類、サイズなどで昇順・降順に並べ替える。名前順では数字を含む名前の並びを確認する。
- [ ] 名前、日付、種類、サイズなどでグループ化し、グループを開閉・解除する。
- [ ] 対応する詳細列の絞り込みで、種類や日付などの表示条件を選ぶ。
- [ ] ファイル名拡張子と隠しファイル・隠しフォルダーの表示をそれぞれ切り替える。
- [ ] 保護されたオペレーティングシステムのファイルと空のドライブの表示を設定する。
- [ ] ファイルとフォルダーの種類別アイコン、ショートカットや同期状態のオーバーレイを表示する。
- [ ] 対応する画像、動画、文書のサムネイルを表示し、アイコンのみの表示に切り替える。
- [ ] 状態バーで一覧件数・選択件数・取得できる選択ファイルのサイズを確認する。
- [ ] ファイルにポインターを置き、名前や詳細のヒントを確認する。
- [ ] 空フォルダー、読み込み中、部分表示、読み込み失敗を区別できる。

列の選択・グループ化とファイル種別ごとのメタデータは Shell の表示機能に含まれる。[表示とコンパクト表示](https://support.microsoft.com/en-us/windows/experience/fileexplorer/file-explorer-in-windows) · [リスト表示の仕様](https://learn.microsoft.com/en-us/windows/win32/uxguide/ctrl-list-views) · [Windows プロパティシステム](https://learn.microsoft.com/en-us/windows/win32/properties/property-system-overview)

### プレビューと詳細

- [x] ツールバー右端から詳細ペインとプレビューペインを独立して切り替える。
- [ ] `Alt+P` でプレビューペインを切り替え、選んだファイルをアプリで開く前に確認する。
- [ ] `Alt+Shift+P` で詳細ペインを切り替え、選択の概要・メタデータを確認する。
- [ ] 非対応形式、プレビューハンドラーの不在、取得失敗、OS によるプレビュー制限を区別する。
- [ ] 詳細ペインまたはプロパティで、対応形式のタグ・評価・タイトルなどを編集する。

プレビュー制限は出所・ファイル形式・更新状況で変わる。2025 年 10 月の更新で Web 由来のマーク付きファイルと Internet Zone の共有に制限が追加された。2026 年 9 月の段階配信更新では、Web から取得した HTML は警告を確認してプレビューする形式となり、対応する PDF などは自動プレビューに変わった。[プレビュー制限の追加](https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/10/file-explorer-automatically-disables-the-preview-feature-for-files-downloaded-from-the-internet) · [KB5124010](https://support.microsoft.com/en-us/servicing/os/windows-11/2026/09/kb5124010-windows-11-24h2-25h2-update)

## 4. 選択・入力・コマンド

- [x] 「Altove＋Windows」で Windows のクラシック項目をテーマ連動メニューに取り込み、Esc で閉じる。
- [x] Windows の項目だけをテーマ連動の右クリックメニューとして表示する。アイコンがない項目もアイコンがある項目とラベルの左端を揃える。
- [x] ホバーで親の横にサブメニューを開き、マウスと矢印キーで親子の間を移動する。
- [x] メニューキーで開き、アクセスキーでサブメニューを展開し、F5 で再読み込みする。
- [x] 右クリック設定で項目をドラッグして並べ替え、同じ行で表示方法を切り替える。
- [ ] クリック、矢印キー、先頭文字の入力で項目に移動・選択する。`Home`・`End` で一覧の先頭・末尾へ移動する。
- [ ] `Ctrl+クリック` や `Ctrl+矢印` と `Space` で非連続の項目を選ぶ。
- [ ] `Shift+クリック` や `Shift+矢印` で連続範囲を選ぶ。
- [x] 一覧の空白から矩形ドラッグで項目を選ぶ。一覧端では自動スクロールし、Esc で元の選択に戻る。
- [x] 一覧の空白クリックで選択と編集中のパスや名前を解除する。検索語と結果は保持する。
- [ ] `Ctrl+A` で全選択し、解除・選択の反転を行う。
- [ ] 項目チェックボックスを表示して、マウスやタッチで複数選択する。
- [ ] `Tab`・`Shift+Tab`・`F6` で領域間を移動する。ツリーを矢印キーで操作する。
- [ ] コマンドバーに現在の場所・選択に応じた操作を表示し、利用不可の操作を区別する。
- [ ] 項目、フォルダー、ドライブ、一覧の空白部に応じた右クリックメニューを開く。
- [ ] `Shift+F10` やタッチの長押しでメニューを開く。「その他のオプションを表示」や `Shift+右クリック` で追加コマンドを確認する。
- [ ] キーボード操作で実行・キャンセルし、実行後に一覧や元のコントロールへフォーカスを戻せる。
- [ ] スクリーンリーダーで、場所、タブ、ツリーの展開状態、選択、列見出し、メニュー、ダイアログを把握・操作する。
- [ ] テキストサイズ・拡大率・コントラスト・テーマを変えても、フォーカスと選択状態を識別できる。

主要なコマンドはコマンドバー、コンテキストメニュー、キーボードから操作できる。[エクスプローラーの操作](https://support.microsoft.com/en-us/windows/experience/fileexplorer/file-explorer-in-windows) · [キーボードショートカット](https://support.microsoft.com/en-us/accessibility/windows/keyboard-shortcuts-in-windows) · [スクリーンリーダーでの操作](https://support.microsoft.com/en-us/accessibility/windows/use-a-screen-reader-to-explore-and-navigate-file-explorer-in-windows)

## 5. 検索

- [ ] `Ctrl+F`・`Ctrl+E`・`F3` で検索を開始し、ファイル名・フォルダー名で検索する。
- [ ] フォルダー直下、サブフォルダーを含む範囲、ドライブ、PC、ホームなどから検索範囲を選ぶ。
- [ ] 名前の一部・完全な名前・拡張子で検索する。引用符や条件指定で対象を絞る。
- [x] 大文字と小文字の区別、単語全体の一致、正規表現を切り替える。
- [x] 検索結果から開いたフォルダーを履歴順に戻り、検索語、選択、スクロール位置を復元する。
- [ ] 更新日時、種類、サイズなどで結果を絞る。利用可能な場合はシステム項目や圧縮フォルダーを検索対象に含める。
- [ ] Advanced Query Syntax（AQS）の条件、比較、日付範囲、複合条件で検索する。
- [ ] 対応するファイル形式・場所で本文やメタデータを検索する。
- [ ] 実行中・完了・0 件・検索できなかった範囲を判別する。条件の変更、検索の中断、元の一覧へ戻る操作を行う。
- [ ] 結果の名前、種類、更新日時、元のフォルダーを確認し、並べ替え・表示形式を変更する。
- [ ] 結果からファイルを開き、元のフォルダーを開く。選択結果をコピー・削除・プロパティ表示する。
- [ ] 検索履歴の候補を確認・消去する。Windows Search の索引対象と設定を確認する。
- [ ] サインイン・ポリシーが許す環境で、ホームからクラウドのファイルを検索する。

本文検索の可否は索引範囲、形式、コンテンツ処理機能、ファイル実体の取得状態で変わる。対応 PC の意味検索は機器と Windows の機能に依存する。[Windows でファイルを検索](https://support.microsoft.com/en-us/windows/experience/storage-filemanagement/find-your-files-and-apps-in-windows) · [AQS](https://learn.microsoft.com/en-us/windows/win32/lwef/-search-2x-wds-aqsreference) · [検索インデックス](https://support.microsoft.com/en-us/windows/experience/performance-optimization/search-indexing-in-windows)

## 6. ファイル・フォルダー操作

### 開く・新規作成・名前変更

- [ ] ダブルクリック・`Enter` でファイルを既定アプリに渡す。フォルダーは一覧で開く。
- [ ] 「プログラムから開く」でアプリを選ぶ。一度だけ使うか、既定の関連付けを変更するか選ぶ。
- [ ] `.lnk` を開く。プロパティからリンク先情報を確認し、対応する項目の場所を開く。
- [ ] 選択したファイルに応じて編集・印刷・管理者として実行などの登録済み操作を呼ぶ。
- [ ] `Ctrl+Shift+N` または新規メニューでフォルダーを作る。
- [ ] 新規メニューからショートカットや登録済み種類のファイルを作成する。
- [ ] `F2` でファイル・フォルダーを改名する。入力の確定・キャンセルを行う。
- [ ] 拡張子の変更を確認する。予約名、禁則文字、末尾の空白・ピリオド、同名衝突を扱う。
- [ ] 複数選択を同じ基底名と連番で一括改名する。

利用できる開く・新規作成コマンドは、種類とアプリの登録に依存する。[シェルのコンテキストメニュー](https://learn.microsoft.com/en-us/windows/win32/shell/context) · [Windows のパス・名前規則](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)

### コピー・移動・リンク・ドラッグ

- [ ] `Ctrl+C`、`Ctrl+X`、`Ctrl+V` とメニューで、単一または複数項目をコピー・移動する。
- [x] 切り取り状態を表示し、貼り付け先で移動を実行する。貼り付けを行うまで元の項目を残す。
- [ ] ファイルと階層を含むフォルダーを、タブ・別ウィンドウ・別ドライブ間で転送する。
- [ ] Windows のクリップボード経由でデスクトップや対応する別アプリとファイルを受け渡す。
- [ ] 「パスのコピー」または `Ctrl+Shift+C` で、選択項目のパスをテキストとしてコピーする。
- [ ] 「ショートカットの貼り付け」や「送る」から、対応する場所にショートカットを作る。
- [ ] フォルダー、別ウィンドウ、外部アプリへドラッグし、ドロップ前にコピー・移動・リンク・操作不可を判別する。
- [ ] 通常のローカル操作では同一ボリューム内のドラッグは移動、別ボリュームはコピーとなる。保存先に応じた既定動作を確認する。
- [ ] ドラッグ中の `Ctrl` でコピー、`Shift` で移動、`Alt` でショートカット作成を指定する。
- [ ] 右ボタンでのドラッグ後、対応する場所でコピー・移動・ショートカット作成・キャンセルを選ぶ。
- [ ] 対応ビルドでは、アドレスバーのパンくずをドロップ先として利用する。

仮想フォルダー、ネットワーク、外部アプリでは、転送先が対応する動作が異なる。[Shell のドラッグとクリップボード](https://learn.microsoft.com/en-us/windows/win32/shell/dragdrop) · [Explorer のショートカット](https://support.microsoft.com/en-us/accessibility/windows/keyboard-shortcuts-in-windows) · [パスのコピー](https://blogs.windows.com/windows-insider/2022/01/27/announcing-windows-11-insider-preview-build-22543/) · [パンくずへのドラッグ](https://support.microsoft.com/en-us/windows/deployment/updates-lifecycle/inside-this-update)

### 衝突・進捗・失敗

- [ ] ファイルが同名の場合に置換、スキップ、比較して選択を行う。複数の衝突では選択の一括適用を確認する。
- [ ] 同名フォルダーへのコピー・移動でフォルダーの結合と内部ファイルの衝突を扱う。
- [ ] 同じ場所へのコピーと移動、子孫フォルダーへの移動、転送元・転送先の消失を扱う。
- [ ] 長時間の操作で、進捗・対象・残りの見込みを表示する。提供される操作では一時停止・再開・キャンセルを使う。
- [ ] 容量不足、使用中のファイル、アクセス拒否、読み取り専用、パス制限、接続切断の理由を確認する。
- [ ] 必要な場合は Windows の権限確認を表示し、再試行・スキップ・中止を扱う。
- [ ] 一括操作の部分成功と中断を判別し、完了した項目と残った項目を確認する。
- [ ] 対応する直前の操作を `Ctrl+Z` で元に戻し、`Ctrl+Y` で再実行する。

Windows のファイル操作は、開始できた操作でも項目単位で失敗・中断が起こりうる。[IFileOperation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifileoperation) · [操作フラグと競合時の扱い](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-setoperationflags) · [中断状態の確認](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-getanyoperationsaborted)

### 削除・ごみ箱

- [ ] `Delete` やメニューで、対象が対応する場合はごみ箱へ移動する。
- [ ] ごみ箱を利用できない場所や容量条件で、完全削除になることを確認してから実行する。
- [ ] `Shift+Delete` で完全削除を選び、確認・キャンセルを行う。
- [ ] ごみ箱を開き、名前、元の場所、削除日時などを確認する。
- [ ] ごみ箱の単一・複数項目を元の場所へ復元する。復元先の同名・アクセス拒否を扱う。
- [ ] ごみ箱内の選択項目を完全削除する。全体を空にする。
- [ ] ごみ箱の容量・確認ダイアログ・ドライブ単位の設定を確認する。

ごみ箱の扱いは保存先と設定に依存する。[削除とごみ箱を探す](https://support.microsoft.com/en-gb/windows/experience/storage-filemanagement/find-the-recycle-bin-in-windows) · [Shell の削除操作](https://learn.microsoft.com/en-us/windows/win32/shell/manage) · [空にする処理](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shemptyrecyclebinw)

## 7. プロパティ・設定

### 項目のプロパティ

- [ ] `Alt+Enter` でプロパティを開き、名前、種類、場所、サイズ、ディスク上のサイズ、日時を確認する。
- [ ] フォルダーの容量と配下のファイル・フォルダー件数を集計し、複数選択の集計値も確認する。
- [ ] 読み取り専用・隠し属性などを確認・変更する。フォルダーでは適用範囲を選ぶ。
- [ ] ファイル形式固有の項目を詳細タブで確認・編集する。可能な場合は個人情報とプロパティを削除する。
- [ ] フォルダーの種類、表示用アイコンなどをカスタマイズする。
- [ ] ドライブ名、ファイルシステム、容量、使用量、空き容量を確認する。
- [ ] 対応する場所で共有・セキュリティ情報を確認する。許可、拒否、継承、所有者、有効なアクセスを扱う。
- [ ] 対応するファイルシステムで、圧縮・暗号化・索引対象などの詳細属性を確認・変更する。
- [ ] バックアップがある項目で「以前のバージョン」を表示し、開く・復元・別の場所へ復元を行う。

プロパティの読み書きとタブの有無は項目種別、ファイルシステム、権限などで変わる。[プロパティシステム](https://learn.microsoft.com/en-us/windows/win32/properties/property-system-overview) · [アクセス制御](https://learn.microsoft.com/en-us/windows/security/identity-protection/access-control/access-control) · [ファイル履歴](https://support.microsoft.com/en-us/windows/experience/backup-recovery/backup-and-restore-with-file-history)

### フォルダーオプション

- [ ] フォルダーを同じウィンドウまたは別ウィンドウで開く設定を切り替える。
- [ ] シングルクリックで開く設定と、ダブルクリックで開く設定を切り替える。
- [ ] フォルダーごとの表示形式、ソート、グループ化、列設定を保持する。
- [ ] 同じフォルダー種別に表示を適用し、既定表示にリセットする。
- [ ] 最近使ったファイル・頻繁に使うフォルダー・クラウド由来の項目の表示を設定し、Explorer の履歴を消去する。
- [ ] ナビゲーションペインの全フォルダー表示、現在のフォルダーまでの展開、ライブラリ表示などを設定する。
- [ ] プレビューハンドラー、サムネイル、ヒント、拡張子、ドライブ文字、状態バーの設定を確認する。
- [ ] 一般・表示・検索の設定を変更し、適用・キャンセル・既定値に戻す操作を行う。

設定の一部は Windows のビルドによって異なり、管理ポリシーで変更が制限される。[エクスプローラー設定項目](https://learn.microsoft.com/en-us/windows/apps/develop/settings/settings-common#file-explorer-classic) · [Explorer の管理ポリシー](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-windowsexplorer)

## 8. アーカイブ・仮想の場所・Windows 連携

### アーカイブとディスクイメージ

- [ ] 選択したファイルやフォルダーを ZIP に圧縮する。
- [ ] ZIP の中を閲覧し、対応する ZIP にファイルを追加する。
- [ ] アーカイブから選択項目を取り出す。すべて展開するときは展開先を指定する。
- [ ] 対応ビルドで圧縮ウィザードの形式・詳細設定を選び、7z・TAR を作成する。RAR などの対応アーカイブを開く・展開する。
- [ ] 暗号化・破損・非対応のアーカイブで、実行できない操作の理由を確認する。
- [ ] 対応する ISO ディスクイメージをマウントし、仮想ドライブとして閲覧・取り出しする。

Windows 11 24H2 の追加形式は作成と読み取りで対応が異なる。標準機能による暗号化アーカイブの操作は非対応。[ZIP と対応アーカイブ](https://support.microsoft.com/en-us/windows/experience/storage-filemanagement/zip-and-unzip-files) · [7z・TAR の作成](https://support.microsoft.com/en-us/windows/deployment/updates-lifecycle/inside-this-update) · [Windows ISO のマウント](https://www.microsoft.com/en-us/software-download/windows11)

### ドライブ・共有・クラウド

- [ ] USB ストレージ等の接続・取り外しを一覧に反映し、対応デバイスを安全に取り出す。
- [ ] 対応するドライブのラベル変更、フォーマットの起動、BitLocker の状態・ロック解除などを扱う。
- [ ] ネットワークのコンピューター・共有一覧を開く。ネットワーク探索が無効な場合は状態を確認する。
- [ ] 共有に UNC パスで接続し、必要に応じて Windows の資格情報入力を使う。
- [ ] ネットワークドライブに文字を割り当て、再サインイン時の再接続を設定し、割り当てを解除する。
- [ ] ファイルやフォルダーの LAN 共有を設定し、共有の解除と共有権限を確認する。
- [ ] Windows の共有画面から対応アプリ・近距離共有などへファイルを渡す。
- [ ] OneDrive 同期フォルダーを開き、オンラインのみ、ローカル利用可能、常に保持、同期中・同期エラーを識別する。
- [ ] オンラインのみのファイルを開くときの取得、端末に常に保持、空き領域を増やす操作を扱う。
- [ ] OneDrive の共有リンク、編集・表示権限、バージョン履歴を、対応するアカウントで利用する。

クラウド、近距離共有、ネットワークドライブ、暗号化は、Windows の機能、接続状態、利用権限に依存する。[ネットワーク共有](https://support.microsoft.com/en-us/windows/experience/connectivity-networking/file-sharing-over-a-network-in-windows) · [Windows の共有](https://support.microsoft.com/en-us/windows/experience/connectivity-networking/share-files-in-windows) · [OneDrive ファイル オンデマンド](https://support.microsoft.com/en-gb/onedrive/save-disk-space-with-onedrive-files-on-demand-for-windows) · [BitLocker](https://support.microsoft.com/en-us/windows/security/encryption/bitlocker-drive-encryption)

### シェルの場所とアプリ連携

- [ ] ライブラリを開き、複数の実フォルダーをまとめて表示する。追加・除外と既定の保存先を設定する。
- [ ] ギャラリーで写真を時系列表示し、表示対象のフォルダーを選ぶ。
- [ ] 登録されたシェル拡張のコマンドやオーバーレイを、対象の種類に応じて利用する。
- [ ] 背景やフォルダーから、現在の場所を Windows Terminal などの対応アプリに渡す。
- [ ] 接続した携帯機器を対応する方法で閲覧する。利用可能な環境では、リンク済み Android 端末のファイルにアクセスする。
- [ ] Windows Subsystem for Linux（WSL）を使う環境で、`\\wsl$` などの Linux ファイルの場所を開く。
- [ ] シェルの仮想項目で、場所の開き方と利用可能な操作をその項目に合わせて扱う。

ライブラリ、ギャラリー、端末、拡張機能は通常のディレクトリと異なる操作を提供する場合がある。[Windows ライブラリ](https://learn.microsoft.com/en-us/windows/client-management/client-tools/windows-libraries) · [ギャラリー](https://support.microsoft.com/en-us/servicing/os/windows-11/2023/10/october-31-2023-kb5031455-os-builds-22621-2506-and-22631-2506-preview) · [Explorer へのアプリ統合](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/integrate-packaged-app-with-file-explorer) · [スマートフォン連携](https://support.microsoft.com/en-us/windows/experience/fileexplorer/setting-up-and-using-your-phone-in-file-explorer) · [WSL のファイルシステム](https://learn.microsoft.com/en-us/windows/wsl/filesystems)

## 9. 複数の機能をまたぐ確認

- [ ] 大量の項目を表示中でも、移動・選択・検索・更新を続けられる。別タブの結果や古い検索結果が現在の一覧に混ざらない。
- [ ] 別アプリによる追加・改名・削除、ドライブ切断、監視できない場所で、表示が更新または復旧する。
- [ ] 日本語、絵文字、数字、長いパス、大小文字、複数のドットを含む名前を表示・検索・操作する。
- [ ] ショートカット、シンボリックリンク、ジャンクション、ハードリンクの表示・移動・削除で対象とリンクの扱いを確認する。
- [ ] ローカル NTFS、リムーバブルドライブ、ネットワーク共有、クラウドのプレースホルダーで、同じ操作の可否と結果を照合する。
- [ ] 同名、読み取り専用、使用中、容量不足、権限不足、失敗と成功が混在する一括操作で、実際のファイルと結果表示が一致する。
- [ ] ごみ箱からの復元、完全削除、切り取り後の貼り付け中断、上書きのキャンセルで操作後の状態を確認する。
- [ ] キーボード・マウス・タッチ・スクリーンリーダーで、同じ主要操作に到達できる。

比較結果には Windows のビルド、ファイルシステム、接続先、権限、関連する設定を記録する。

# Windows UI のバックグラウンド検証

Windows 11 のユーザーセッションと PowerShell 7.2 以上で実行する。ケースごとに別の Windows デスクトップと Altove プロセスを作り、指定したケースを並列で走らせる。どのケースも入力デスクトップを切り替えず、作成したウィンドウだけに操作を送る。

## 実行

リポジトリのルートで実行する。

```powershell
& ./tests/ui/Run.ps1 -List
& ./tests/ui/Run.ps1 -Scenario ContextMenu,ThemeGroups,NativeMenu -Parallel 3
```

`-Scenario` に変更境界だけを指定する。上の例は3ケースを選ぶ。既定では Release をテスト専用の出力先へ一度ビルドする。既存の exe を使う場合は PowerShell から次のように指定する。

```powershell
& ./tests/ui/Run.ps1 -Scenario ContextMenu -Binary ./target/context-menu/release/altove.exe
```

## ケース

- `ContextMenu` は Dracula 配色で右クリックし、Altove メニューの背景・項目・アイコンが描画され、Esc で閉じることを確認する。
- `ContextMenuLayout` は保存済みの並び順と項目・区切り線の非表示を読み込み、一覧ウィンドウの外に表示されたメニューをクリックして操作できることを検証する。
- `ThemeGroups` はライトとダークを別の領域で表示し、検索からプリセットを適用できることを確認する。カスタムテーマの試写、保存、再編集、削除時にシステム配色へ戻る操作も検証する。
- `NativeMenu` は Windows が生成するクラシックメニューのウィンドウとその描画を検証する。選択した項目の実行はこのケースの対象外。
- `ThemedWindowsMenu` は「Altove＋Windows」と「Windows（テーマに連動）」で Shell 項目を取得し、所有ウィンドウの外まで Dracula 配色で描画して Esc で閉じることを検証する。
- `MenuCascade` は親を残すサブメニューのホバー展開、親子間のポインター移動、キーボード操作、別の枝への切替、メニュー外クリックによる終了を検証する。
- `MenuTiming` は同じフォルダーの Windows メニューを12回開く。非表示デスクトップ内の待機ヘルパーを交互に停止し、起動直後と準備済みのヘルパーを比較する。`menu-timing.csv` に表示を最初に取得した時刻と Shell 項目の受信時間を出す。
- `WorkspaceLayout` はナビと一覧、一覧と右ペイン、詳細とプレビューの境界をドラッグし、描画位置と保存された寸法を検証する。
- `ColumnInsertion` は詳細列を先頭にドラッグし、挿入線の描画と並べ替えの保存を検証する。
- `QuickAccess` は入れ子のショートカットの表示、グループの開閉、フォルダー移動を検証する。
- `WindowAndAddress` は曖昧一致の補完、マウス側面ボタン、同一プロセスへの追加起動、タブの並べ替え・切り離し・再結合、18タブの統合を検証する。
- `TitleBar` はタブとウィンドウ操作が最上段に収まること、タブ操作とタブの横スクロール、上辺のリサイズ判定、ウィンドウの最小化・最大化・復元・閉じる操作を検証する。スナップ レイアウトは最大化ボタンのヒットテストまでを確認する。
- `QuickAccessMenu` は左ペインの右クリックメニューから別タブを開き、ホームのフォルダーをクイックアクセスから削除できることを検証する。
- `QuickAccessPins` はフォルダーと非アクティブなタブの右クリック登録、フォルダーのグループ内へのドロップ、複数・単独タブのドロップ、ファイルの拒否、再起動後の登録先の表示を検証する。
- `WindowDrag` はタブ行の空白の判定、右ドラッグの既定値と有効時の移動、最大化からの復元、通常の右クリックメニューを検証する。
- `FolderSizes` は空フォルダーと配下にファイルがあるフォルダーのサイズ表示を確認し、下位フォルダー内のファイル追加・容量変更・フォルダー間の移動・削除が自動で反映されることを検証する。
- `ItemDisplayModes` は「項目の表示」で左ドラッグを始めた表示方法が複数行に適用されること、ボタンを離すと適用が止まること、Shift＋クリックの逆順の範囲適用が保存されることを検証する。
- `JapaneseInput` は IME の開始・キャンセルメッセージでアドレス欄の選択が残り、日本語と絵文字を含むフォルダー名を UTF-16 の文字メッセージで入力できることを検証する。
- `ExplorerMouse` は単独タブのドラッグによるウィンドウ移動、複数タブのドラッグ中のクイックアクセス行の位置、元ウィンドウの一覧にドロップしたときの切り離し先の画面座標、Ctrl＋ホイールの表示切替、フォルダーとタブの中クリック、フォルダーのシングルクリックを検証する。

ケースはウィンドウをキャプチャし、領域の色や描画内容を検証する。`NativeMenu` の自動ビルドには Cargo の `ui-test-visuals` 機能を追加する。このビルドでは、テストランナーが指定した非入力デスクトップ上でのみ最前面チェックを省き、Windows のメニューを実際に描画する。通常の Release の最前面制御は、このケースでは未検証。`-Binary` と `NativeMenu` を併用するなら、同機能でビルドした exe を渡す。 [PrintWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-printwindow) · [SetForegroundWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow)

## 証跡と隔離

- `target/ui-test-runs/<run>/summary.json` にケース別の結果を出す。各ケースのディレクトリに PNG、Altove の標準出力・標準エラー、ワーカーのログ、`result.json` が残る。`-OutputRoot` で出力先を選べる。
- 各プロセスは専用の `LOCALAPPDATA` を使う。テスト用の exe もケース単位で複製するため、実行中の通常版と別のファイルを使う。
- 既定で各ケース45秒まで実行する。失敗またはタイムアウトが1件でもあれば、実行コマンドは終了コード1を返す。タイムアウトや中断時は、そのケース用のプロセスと子プロセスを終了する。

新しい検証では `tests/ui/Scenarios.cs` に独立したケースを追加し、`Run.ps1` のケース一覧へ登録する。

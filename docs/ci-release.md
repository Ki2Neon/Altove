# Windows CI と GitHub Release

GitHub Actions は `main` 向けの Pull Request、`v*` タグのプッシュ、手動実行で Windows x64 MSVC の Release ビルドを作る。Actions の成果物 `Altove-windows-x64` に、ポータブル ZIP、MSI インストーラー、両方の SHA-256 ファイルを保存する。それぞれに Altove 本体と Material Symbols のライセンスを含める。

ビルドには `rust-toolchain.toml` と `Cargo.lock` を使う。Windows SDK から x64 の `fxc.exe` を選び、GPUI のシェーダーをコンパイルする。Visual C++ のランタイムは静的にリンクする。 [Windows ランナーの SDK](https://github.com/actions/runner-images/blob/main/images/windows/Windows2025-Readme.md#installed-windows-sdks) · [GPUI のビルド処理](https://docs.rs/crate/gpui/0.2.2/source/build.rs)

## リリース

`docs/releases/<タグ名>.md` に、利用者が確認できる変更を日本語で記載する。見出しは `### 追加`、`### 改善`、`### 修正`、`### 互換性` から該当するものを選ぶ。見出しの下に変更を箇条書きで少なくとも1件記載する。

```markdown
### 追加

- 設定に、起動時に表示する場所を選べる項目を追加。
```

リリースノートを公開対象のコミットに含め、そのコミットにバージョンタグを付けて push する。たとえば `v0.1.0` のリリースノートは `docs/releases/v0.1.0.md` に置く。

```powershell
git tag -a v0.1.0 -m "Altove 0.1.0"
git push --atomic origin main v0.1.0
```

タグのビルドと検証が成功すると、タグが指すコミットの Markdown を本文として GitHub Release を公開する。リリースノートの欠落、空ファイル、有効な見出し内に変更項目がない場合は公開処理が失敗する。成果物は `Altove-v0.1.0-windows-x64.msi`、`Altove-v0.1.0-windows-x64.zip` とそれぞれの `.sha256`。`v0.1.0-rc.1` のようなタグはプレリリースになる。 [GitHub CLI のリリース作成](https://cli.github.com/manual/gh_release_create)

公開済みタグを付け直した場合も、タグのビルドと検証を実行する。公開済みのリリースノートと配布ファイルは保持する。

## MSI でインストールする

Windows 11 x64 で MSI を開くと、現在のユーザーの `%LOCALAPPDATA%\Programs\Altove` にインストールされ、スタートメニューに Altove が追加される。Windows の「インストールされているアプリ」からアンインストールできる。設定は `%LOCALAPPDATA%\Altove` に保持する。

更新は Altove を閉じて新しい MSI を開く。同じ `X.Y.Z` のプレリリースと正式版も、同じインストールを置き換える。 [Windows Installer のバージョン](https://learn.microsoft.com/windows/win32/msi/productversion)

## ローカルで同じパッケージを作る

Windows SDK、Rust、MSVC、WiX 6 を入れた環境で次を実行する。出力先は `target/ci-dist`。 [WiX 6.0.2](https://www.nuget.org/packages/wix/6.0.2)

```powershell
& ./.github/scripts/build-windows.ps1 -Label local
& ./.github/scripts/build-installer.ps1 -Label local
```

CI の使い捨てランナーでは MSI のインストール、更新、アンインストールをサイレントで検証する。表示の確認は必要なケースを選んで実行する。 [Windows UI のバックグラウンド検証](ui-verification.md)

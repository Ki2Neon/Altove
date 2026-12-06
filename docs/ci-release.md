# Windows CI と GitHub Release

GitHub Actions は `main` への push、`main` 向けの Pull Request、手動実行で Windows x64 MSVC の Release ビルドを作る。Actions の成果物 `Altove-windows-x64` に、ポータブル ZIP、MSI インストーラー、両方の SHA-256 ファイルを保存する。それぞれに Altove 本体と Material Symbols のライセンスを含める。

ビルドには `rust-toolchain.toml` と `Cargo.lock` を使う。Windows SDK から x64 の `fxc.exe` を選び、GPUI のシェーダーをコンパイルする。Visual C++ のランタイムは静的にリンクする。 [Windows ランナーの SDK](https://github.com/actions/runner-images/blob/main/images/windows/Windows2025-Readme.md#installed-windows-sdks) · [GPUI のビルド処理](https://docs.rs/crate/gpui/0.2.2/source/build.rs)

## リリース

公開するコミットにバージョンタグを付けて push する。

```powershell
git tag -a v0.1.0 -m "Altove 0.1.0"
git push origin v0.1.0
```

タグのビルドが成功すると、GitHub Release に `Altove-v0.1.0-windows-x64.msi`、`Altove-v0.1.0-windows-x64.zip` とそれぞれの `.sha256` が公開される。`v0.1.0-rc.1` のようなタグはプレリリースになる。通常の push・Pull Request・手動実行では Actions の成果物を生成する。 [GitHub CLI のリリース作成](https://cli.github.com/manual/gh_release_create)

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

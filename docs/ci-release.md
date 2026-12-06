# Windows CI と GitHub Release

GitHub Actions は `main` への push、`main` 向けの Pull Request、手動実行で Windows x64 MSVC の Release ビルドを作る。Actions の成果物 `Altove-windows-x64` に、実行ファイルと Material Symbols のライセンスを含む ZIP、SHA-256 ファイルを保存する。

ビルドには `rust-toolchain.toml` と `Cargo.lock` を使う。Windows SDK から x64 の `fxc.exe` を選び、GPUI のシェーダーをコンパイルする。Visual C++ のランタイムは静的にリンクする。 [Windows ランナーの SDK](https://github.com/actions/runner-images/blob/main/images/windows/Windows2025-Readme.md#installed-windows-sdks) · [GPUI のビルド処理](https://docs.rs/crate/gpui/0.2.2/source/build.rs)

## リリース

公開するコミットにバージョンタグを付けて push する。

```powershell
git tag -a v0.1.0 -m "Altove 0.1.0"
git push origin v0.1.0
```

タグのビルドが成功すると、GitHub Release に `Altove-v0.1.0-windows-x64.zip` と `.sha256` が公開される。`v0.1.0-rc.1` のようなタグはプレリリースになる。通常の push・Pull Request・手動実行では Actions の成果物を生成する。 [GitHub CLI のリリース作成](https://cli.github.com/manual/gh_release_create)

## ローカルで同じパッケージを作る

Windows SDK、Rust、MSVC を入れた環境で次を実行する。出力先は `target/ci-dist`。

```powershell
& ./.github/scripts/build-windows.ps1 -Label local
```

CI の自動処理はコンパイルとパッケージ作成。表示の確認は必要なケースを選んで実行する。 [Windows UI のバックグラウンド検証](ui-verification.md)

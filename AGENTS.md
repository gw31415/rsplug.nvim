# Repository guidance

- TOMLとJSON lockからLua/Neovimのpackを生成する。出力の決定性とlock/cache identityを維持する。
- lazy-loadingを変更するときは生成packを比較し、実際のNeovim挙動を確認する。確認はtmux上で `nvim -n` を起動し（単体で試すときは `NVIM_APPNAME=<使い捨て名>` と `--clean -u NONE -i NONE`、生成packを試すときはfixtureの `packpath` を使う）、`tmux send-keys -l` で1文字ずつ（0.1秒程度の間隔で）実キーを送り、`tmux capture-pane -p` で画面を読む。状態は `luafile` で流したスクリプトから結果をファイルに書き出して見る。`nvim_input` での入力はマッピングの横取りなどを見逃すことがあるため、キー操作の確認には使わない。
- Rust変更には影響に応じて `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` を使う。`cargo check -q` は使わない。
- コミット・push・履歴変更はユーザーが明示的に依頼した範囲で行い、秘密情報を出力しない。

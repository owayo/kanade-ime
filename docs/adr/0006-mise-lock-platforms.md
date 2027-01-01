# 0006 mise のロック対象を開発と CI で使う 4 環境に固定する

採用

macOS で `make setup` と depup を実行すると、mise が Windows ARM64 用の conda の Make 4.4.1 を解決できず、ロックの更新に失敗した。既存のロックだけで導入できる環境でも、更新時に同じ問題が起きる。

`mise.toml` の `lockfile_platforms` に Linux x64、macOS arm64、macOS x64、Windows x64 を指定する。これらは従来から Make の取得先を記録していた環境である。インストーラーの配布対象は引き続き Apple Silicon Mac と Windows x64 とする。

対象を追加するときは、固定しているツールをその環境で取得できることを確認し、`mise.lock` も更新する。

# ユーザー辞書の管理

設定画面の「ユーザー辞書」から、単語を登録・編集・削除できます。以前の版で登録した辞書もそのまま使えます。保存先は、データディレクトリの `mozc/user_dictionary.db` です。ファイルの形式は以前の版と同じです。

登録した語は、入力した読み全体が登録した読みと一致したときに、候補の先頭に出ます。ひらがなとカタカナの読みは区別しません。同じ読みの語は 9 件まで使います。品詞は保存しますが、活用形は作りません。動詞や形容詞は、変換したい形ごとに登録してください。CLI の `pos` に `suggestion_only` を指定した語は入力中のサジェストにだけ出し、`suppression_word` を指定した表記は、その読みの候補とサジェストから外します。除外したアプリやプライベートと指定された欄では、登録した語を使いません。

「単語を登録…」で読み・単語・品詞・保存先を指定し、「保存」を押します。辞書を指定しなければ「Kanade 手動登録」を使います。辞書の作成、名前の変更、削除も同じ画面で行えます。削除前には対象を確認し、保存前の編集を閉じるときは破棄するか選べます。

「候補・訂正記録」の「辞書へ登録…」を押すと、読みと単語が登録フォームに入ります。内容を確認し、「保存」を押して登録してください。ユーザー辞書の単語一覧は50件ずつ表示します。

入力中の内容を確定し、操作が落ち着くと、ファイルに保存してすぐに変換へ反映します。処理中は同じ変更を再送せず、「一覧・処理状況を更新」で確認できます。別の操作で辞書が更新された場合は、最新の一覧から編集を開き直してください。

同梱の署名済みCLIでも管理できます。

まず一覧を取得します。`revision` はファイル全体の版、`dictionary_index` と `entry_index` はその版における位置です。JSON内の `REVISION` を取得した値に置き換えてください。

```bash
KANADE_UI="$HOME/Library/Input Methods/Kanade.app/Contents/Helpers/Settings.app/Contents/MacOS/kanade-ui"
"$KANADE_UI" dictionary list
"$KANADE_UI" dictionary list 50
```

単語を追加する場合は、次の内容を `edit.json` に保存します。辞書を指定しなければ「Kanade 手動登録」を使います。`pos` は省略時に名詞です。指定する場合は品詞名を英語の小文字で記述します。たとえば `noun`、`proper_noun`、`personal_name` です。

```json
{
  "operation": "upsert",
  "revision": "REVISION",
  "entry": { "reading": "かなで", "value": "奏", "pos": "noun" }
}
```

```bash
"$KANADE_UI" dictionary edit edit.json
"$KANADE_UI" dictionary status
"$KANADE_UI" dictionary status JOB_ID
"$KANADE_UI" dictionary cancel JOB_ID
```

編集はジョブとして受け付けます。未確定入力も文書への反映待ちもなく、最後の入力から2秒以上経つと保存します。待機は最大10分で、その間は取り消せます。保存が始まった後の取り消しは拒否します。同時に実行できる編集は1件です。

`ready` は保存と反映の完了、`failed` は失敗です。`saved_revision` があれば、ファイルは書き換わり、変換にも反映しています。このとき `reason` が `directory_sync_failed` なら、電源断などに備えたディスクへの書き出しを確認できていません。保存した変更を勝手に元へ戻すことはありません。エンジンは起動時にもこのファイルを読み込みます。起動時にファイルを読めない場合は、登録した語を使わずに変換を続けます。ジョブの状態は直近16件だけをメモリに持ち、再起動すると消えます。再起動後は一覧の `revision` で保存結果を確かめてください。

一覧を取得してから別の編集が保存されていれば、`revision_conflict` で拒否します。最新の一覧を取り直し、対象の位置を確かめてから編集してください。未対応の保存形式や未知のprotobufフィールドがあれば、データを落とさずに編集を拒否します。

ほかの操作も同じJSONファイルで指定します。

| 操作 | `operation` | 追加する項目 |
|---|---|---|
| 既存の語の更新 | `upsert` | `dictionary_index`、`entry_index`、`entry` |
| 辞書を指定して語を追加 | `upsert` | `dictionary_index`、`entry` |
| 語の削除 | `delete` | `dictionary_index`、`entry_index` |
| 空の辞書の作成 | `create_dictionary` | `name` |
| 辞書名の変更 | `rename_dictionary` | `dictionary_index`、`name` |
| 辞書全体の削除 | `delete_dictionary` | `dictionary_index` |

すべての操作に `revision` が必要です。語には任意の `comment` を付けられます。読み・表記・コメント・辞書名はそれぞれ300バイト以下で、制御文字は使えません。

同じ辞書に同じ読み・表記・品詞の語を追加すると、先に登録した読みを残してコメントを更新します。「かな」「カナ」「ｶﾅ」は同じ読みとして扱います。語の編集で別の語と重なる場合は保存できません。すでに重複している語はコメントの変更や削除ができます。

辞書の作成や改名には、ほかの辞書と異なる名前を使ってください。すでに同じ名前の辞書がある場合、設定画面には見分けるための番号も表示します。この番号は辞書名には含まれません。

訂正記録にある語を明示して登録する場合は、`learning list` で記録を確認し、そのIDを指定します。次の内容を `promotion.json` に保存してください。品詞と登録先は省略できます。

```json
{ "revision": "REVISION", "pos": "noun" }
```

```bash
"$KANADE_UI" learning list
"$KANADE_UI" dictionary promote RECORD_ID promotion.json
```

読みと表記は、文書への反映を確認済みの訂正記録から取得します。削除済みのIDは受け付けません。登録先を省略すると「Kanade 手動登録」に入ります。この操作でKanadeの訂正記録は削除しません。逆に `learning clear` を実行しても、ユーザー辞書へ登録した語は残ります。登録した語を消す場合は、辞書側で削除してください。

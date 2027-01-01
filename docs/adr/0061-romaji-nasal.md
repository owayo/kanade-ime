# 0061 ローマ字の nn で「ん」を区切る

2027 年 1 月 2 日に採用。

[報告 #378](https://github.com/owayo/kanade-ime/issues/378) では、`nn` で「ん」と表示した後に `e` を押すと、2 番目の `n` を次の音にも使って「んね」になっていた。「反映して」の読みが変わるため、変換器は「はんえい」の候補を探せなかった。

[Mozc の標準ローマ字表](https://github.com/google/mozc/blob/master/src/data/preedit/romanji-hiragana.tsv) と同じく、`nn`、`n'`、`xn` の 2 打鍵を「ん」1 文字に使い切る。直後の母音、な行、や行は独立した音として組み立てる。文書に確定するのはこれまでどおり Enter などの確定操作の時点である。再接続して「ん」の表示だけが残っているときも、そのまま打ち続けたときと同じ結果になる。

Windows 11 x64 の Microsoft IME で `IFELanguage::GetJMorphResult` に `FELANG_CMODE_PRECONV` を指定し、`nne`、`nnna`、`nnya`、`nnnya` の読みと、`x`・`l` で始まる小書きかな 30 通りを照合した。単語全体を見て行う Microsoft IME の自動訂正は対象に含めない。奏では「ん」に「な」を続けるときは `nnna` または `n'na` と打つ。[操作ガイド](../usage.md#ローマ字でんと小書きかなを打つ)に打ち方を示す。

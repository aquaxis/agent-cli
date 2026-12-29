# agent-cli

`agent-cli` は、Claude Code 相当の AI エージェント（ツール/思考/ストリーミング REPL）を 1 つのバイナリにまとめた、Rust 製のスタンドアロン CLI です。tmux に依存しません。各プロセスはちょうど 1 つのエージェントを所有し、他のエージェントとはローカルの Unix ドメインソケット IPC を介して通信します。

> The English version is [`README.md`](README.md). （英語版は [`README.md`](README.md) です。本書はそのメンテナンス対象の日本語訳です。）

## 特長

- スタンドアロン — tmux 不要。`agent-cli` を実行するだけです（引数なしは `agent-cli run` と等価）。
- ゼロから実装した Claude Code 相当の REPL。組み込みツールと思考機能を備えます（REPL とツール自体は `claude` CLI を呼び出しません）。`claude` CLI を駆動するのは後述の `claude-cli` バックエンドで、自動生成される設定はこれを選択します。
- メインエージェントとサブエージェント — 端末で起動すると、入力先のエージェントはすべてのプロンプトをサブエージェントに渡し、回答がそろった時点で報告します。プロンプトは空いたままなので、複数のプロンプトを同時に進められます。ツール呼び出しの承認はこれまでどおり利用者が行います。[メインエージェントとサブエージェント](#メインエージェントとサブエージェント)を参照してください。
- 11 のバックエンド: `claude` / `claude-cli` / `codex` / `codex-cli` / `strata` / `maya` / `coralbricks` / `ollama` / `opencode` / `opencode-go` / `llama.cpp`。加えて自分のプロバイダも使えます — `api` キーを含む `[provider.<name>]` セクションはプロバイダになり、OpenAI または Anthropic のワイヤで動きます。[自分のプロバイダ](#自分のプロバイダ)を参照。
- マルチエージェント連携 — 別々のプロセスが `/send <peer> <text>` でプロンプトを交換します（`--report` でターンなしのレポート、`--ask` で回答を待つ ask も指定可能）。
- デタッチドエージェント — `agent-cli spawn`（または `/spawn`）は、起動元プロセスに依存せず独自セッションで動くヘッドレスなピアを作成します。`agent-cli stop <peer>`（または `/stop`）で停止します。自分が起動したピアの稼働中は、その名前と経過時間がプロンプトの上に 1 行で表示されます。
- グループ — 起動したコホートを `--group <id>` でタグ付け（デタッチドな子が継承）。`agent-cli list --group <id>` で絞り込み、`agent-cli groups` で稼働中のコホートを検出します。
- ペルソナファイル（YAML フロントマター + Markdown 本文）でロール、スキル、ツールの許可/拒否リスト、モデル、temperature を定義します。
- ツール呼び出し単位の権限ルール — `config.toml` の `[permissions]` に `tool(pattern)` 形式の `deny` / `allow` を書けるので、「git は可、`rm -rf ~` は不可」を y/N プロンプトに毎回答える代わりに設定として残せます。`deny` は `--auto-approve-tools` や `/auto on` より優先されるため、ヘッドレスな `serve` エージェントに対しても効く唯一のゲートになります。有効なルールは `/permissions` で確認できます。これはミスに対するガードレールであって、サンドボックスではありません。
- 設定ファイルの階層化 — `~/.config/agent-cli/config.toml` を土台として `./.agent-cli/config.toml` がキー単位で上書きするので、プロジェクト側のファイルは設定を置き換えるのではなく絞り込みます。`--config` は複数指定可能でチェーン全体を置き換え、デタッチしたエージェントは全層を引き継ぎます。
- 組み込みツール: `bash` / `read` / `write` / `send_to` / `edit` / `glob` / `grep` / `monitor` / `websearch` / `webfetch` / `list_agents` / `stop_agent`、および明示的に有効化した場合のみの `spawn`。承認モードは実行中に `/auto on` で切り替えられます。
- カスタムスラッシュコマンド — `.agent-cli/commands/` に Markdown ファイルを置くだけで `/<name>` として使えます。`$ARGUMENTS` / `$1`…`$N` / `@file` の展開と、前方一致による自動実行に対応します。
- プロンプトの行編集 — `↑` / `↓` での履歴参照、`Ctrl+A` / `Ctrl+E`、`Esc` でのクリア、`/` コマンド入力中の候補表示（プロンプトの 1 行上）、`Tab` によるコマンド補完。
- `Esc` による実行中プロンプトの停止 — 待機中のプロンプトを破棄し、最後に入力した実行中のプロンプトを取り消します。もう一度押すと次のプロンプトを取り消します。入力中の行は残り、会話もそのまま続けられます。
- 状態の表示 — 作業中のサブエージェントごとに、名前、プロンプトを受け取ってからの時間、作業内容（`working`、`tool bash`、`waiting for approval` など）をプロンプトの上に 1 行で表示します。
- ターンを消費しない結果の受け取り — 子は `send_to` の `delivery="report"` で完了した成果を親へ返せます。親の会話にそのまま追加され、**推論は一切発生しません**（画面には報告1件につき1行のみ）。まとめが必要になった時点で一度だけ統合させれば済みます。既定の `"prompt"` では相手が自分のセッションで応答し、`"ask"` はその応答を待って返します。仕事を配って各自に報告させ、最後に一度だけまとめる、という流れがそのまま書けます。
- エージェント自身による子エージェント管理 — 切り離されたピアの作成（`spawn`）、対話（`send_to`）、自分が作ったピアの一覧（`list_agents`）、停止（`stop_agent`）をすべてツールとして行えます（`spawn` は明示的に有効化した場合のみで、対話式の起動では提供されません）。各エージェントが見られる・止められるのは**自分が作った系統だけ**で、それ以外は理由付きで拒否されます。自律的な生成は `[spawn]`（同時に持てる子の数と生成の深さ）で上限が課されるため、誰も頼んでいない木が際限なく育つことはありません。`agent-cli spawn` / `list` / `stop` / `groups` は従来どおり人間用の無制限な操作です。
- プロンプトからのシェル実行 — Claude Code と同様に `!<コマンド>` と入力すると、モデルを経由せず即座にシェルで実行します（承認プロンプトはありません）。出力は実行しながら逐次表示され、長いコマンドは `Esc` で中断できます。実行したコマンドとその出力はモデルへコンテキストとして渡されるので、続けて「この結果は？」と聞けます。タイムアウト・コンテキスト上限・無効化は `[shell]` で設定します。
- マウスホイールでのスクロールバック — ホイールを回すと、**プロンプト行はその位置に表示したまま**これまでのログを上下にスクロールします。入力中の文字とカーソルはそのまま残り、編集も続けられます。サブエージェントの作業中も同じくスクロールできます。スクロール中の最下行は**文字と背景を反転させた `Message below`（下にメッセージがあります）** を表示し、その間に届いた回答は元の表示に戻ったときに表示されます。最下部まで戻すか `Esc` で元の表示に戻ります。`Esc` での復帰時にはプロンプトが必ず再表示されます。キーボードの操作は変更していません（`↑` / `↓` は従来どおり入力履歴の移動です）。`[ui] mouse_scroll` と `[ui] scrollback_lines` で制御できます。
- マウスでの選択とコピー — **ログ上をドラッグ**すると選択範囲がその場でハイライトされ、ボタンを離すとクリップボードにコピーされます。色は取り除かれ、端末による折り返しも元に戻るため、折り返された 1 行は 1 行のまま貼り付けられます。ライブ表示でもスクロールバック中でも、**サブエージェントの作業中でも**使えます。コピーされるのは離した時点でハイライトされていた範囲です。転送には OSC 52 を使うので、SSH 越しでも「いま見ている端末」のクリップボードに入ります。`[ui] copy_command` を設定すれば `wl-copy` / `xclip` などへパイプでき、`[ui] mouse_select = false` で無効化できます。
- 配色付きの表示 — プロンプトとツール名はシアン、引数はグレー、ツール結果は暗めの黄、回答の見出しと起動バナーはマゼンタ、失敗とエラーは赤、承認プロンプトは黄で表示します。スクロール中の最下行に表示される `Message below` マーカーのみ、文字と背景を反転させる反転表示を使います。回答本文は最も長く読む部分なので着色しません。色は端末に接続されたストリームにのみ出力し、`NO_COLOR` を尊重します。`[ui] color` で常時有効化・無効化もできます。
- 起動時のロゴとアニメーション — 起動時に枠付きの `AGENT CLI` フェイスを 3 色の斜めグラデーションで描き、その下にバージョンを表示します。端末幅に応じて 2 語を横並び（70 桁以上）／縦積み（48 桁以上）／1 行形式に切り替え、UTF-8 でない環境では 1 行形式になります。`[ui] logo_theme` で `ocean`（既定）・`ember`・`matrix` の配色を選び、`[ui] logo_animation` でアニメーションの有無を選びます（`decode`（既定）は decode アニメーションに続けて sweep アニメーションを再生し、`none` は再生しません）。アニメーションは色付き端末で画面が十分に広く高いときに再生され、その間もプロンプトは表示されたままで、入力・エコー・Enter による送信ができます。ロゴは端末が true colour 対応なら true colour、それ以外は 256 色の最も近い色で描き、色のないストリームでは色を付けません。
- スクリプトから利用可能 — `agent-cli run` に質問をパイプで流し込む、あるいは稼働中のエージェントに `agent-cli ask <peer> <text>` で問い合わせて応答だけを標準出力で受け取れます。`agent-cli one-shot "<prompt>"` は 1 つのプロンプトに答えて終了します（REPL なし、他のエージェントからは利用不可）。スクリプトは 1 回の起動で必ず 1 つの回答を得られます（`--quiet` で回答本文のみを出力。エラーは標準エラー出力）。
- 回答と通知はプロンプトの上に表示され、プロンプトは入力中の内容とともに再描画されます。
- 確実なシャットダウン — `/quit`、`/exit`、`Ctrl+D`、`Ctrl+C`、`SIGTERM`、`SIGHUP`（端末を閉じたとき）のいずれでも終了し、IPC ソケットとレジストリのメタデータを自動的に後始末します。実行中の作業がなければ約 1 秒以内です。作業中のサブエージェントには停止のために 1 秒の猶予があり、その後は強制的に終了されます。
- `agent-cli doctor` による自己診断と、ソースツリーの `cargo test --test selftest` による 5 段階のスモークテスト（Provider OK / bash ツール / IPC / 子プロセス登録 / 子プロセスの AI 応答）。
- `agent-cli update` による自己アップデート — インストール先へソースからビルドし直します。既定は `main`、`--ref` で任意のタグ/ブランチを指定できます。`--check` は変更を加えずに最新リリースとの比較だけを報告します。
- `agent-cli --setup-aiprj[=DIR]` による [aiprj](https://github.com/aquaxis/aiprj) のセットアップ — aiprj のインストーラーを実行します。既存の設定ファイルを置き換える前には確認します。[aiprj のセットアップ](#aiprj-のセットアップ) を参照してください。
- MCP クライアント — 外部の Model Context Protocol サーバーを `[[mcp.servers]]` に宣言すると、起動時（対話式の起動では各サブエージェントの起動時）に **stdio**（サブプロセス）または **http**（URL への Streamable HTTP）でツールが検出され、`mcp__<server>__<tool>` としてエージェントに提供されます。`agent-cli mcp list` で確認できます。
- `[runtime] max_tool_iterations` でツール使用ループ上限を設定可能（デフォルト 24、最大 `u32::MAX`）。下記「[info] max tool-use iterations reached」を参照。
- Ollama の `message.thinking` フィールドは、`glm-5.3-flash:cloud` のような思考対応モデル向けに `[thinking]` としてデコードされます（表示されるのはパイプ入力の場合です）。
- オプトインのコンテキスト効率化機能（すべてデフォルト OFF）: Claude プロンプトキャッシュ、opencode ローカル永続セッション、ハイブリッド履歴ウィンドウ管理（要約してから破棄）。[`doc/config.md`](doc/config.md) §11 を参照。

## 対応バックエンド

| kind | API | デフォルトモデル |
|------|-----|--------------|
| claude | Anthropic Claude (Messages, SSE) | `claude-opus-4-7` |
| claude-cli | ローカルの Claude Code CLI を子プロセスとして駆動（API キー不要） | Claude Code 自身のデフォルト |
| codex | OpenAI Chat Completions (SSE) | `gpt-4.1` |
| codex-cli | ローカルの Codex CLI を子プロセスとして駆動（API キー不要） | Codex 自身のデフォルト |
| strata | OpenAI Chat Completions (SSE、キーレスのローカルエンジン) | `strata` |
| maya | OpenAI Chat Completions (SSE、キーレスのローカルエンジン) | `maya` |
| coralbricks | OpenAI Chat Completions (SSE、ホスト型サービス、API キーが必要) | `coralbricks/glm-5.4-value` |
| ollama | Ollama `/api/chat` (NDJSON) | `glm-5.1:cloud` |
| opencode | OpenCode — デュアルモード（下記参照） | `claude-sonnet-4-5` |
| opencode-go | OpenCode Go クラウド（自動設定ショートカット） | `qwen3.8-max` |
| llama.cpp | OpenAI 互換 `/v1/chat/completions` (SSE) | `default` |

`api` キーを含む `[provider.<name>]` セクションは **自分のプロバイダ** になります — 11 の kind に追加されるものであり、11 種自体はそのままです。[自分のプロバイダ](#自分のプロバイダ)を参照。

`opencode` は API キーの有無でモードを選択します:

- **キーなし → ローカルモード。** 稼働中の `opencode serve` にネイティブのセッション API
  （`POST /session` → `POST /session/:id/message`、同期 JSON）で接続します。
  デフォルト `base_url` は `http://127.0.0.1:4096`。
- **キーあり → クラウドモード（OpenCode Zen）。** デフォルトのクラウド `base_url` は
  `https://opencode.ai/zen/v1`、キーの環境変数は `OPENCODE_API_KEY`、`Authorization: Bearer`。
  ワイヤ形式は `[provider.opencode] api` で選択できます: `"openai"`（デフォルト）→
  `POST {base_url}/chat/completions`（SSE, `[DONE]`）、`"anthropic"` →
  `POST {base_url}/messages`（Anthropic SSE）。対応する `base_url`（例: "go" エンドポイント
`https://opencode.ai/zen/go/v1`）と組み合わせてください。クラウドのリクエストには
  安定した `x-opencode-session` ID が付与されます（Go エンドポイントでは必須）。
   [`doc/providers/opencode.md`](doc/providers/opencode.md) を参照。

**`opencode-go`** は、Go 固有のデフォルト値が自動設定される OpenCode の便利なエイリアスです。
`kind = "opencode-go"` と `api_key_env` だけを設定すれば、`base_url`
（`https://opencode.ai/zen/go/v1`）、`api`（`"openai"`）、`model`
（`qwen3.8-max`）が自動的に埋められます。Go エンドポイントはオープンウェイトの
モデルのみを提供します（`claude-*` は `.../zen/v1` 側）。提供中の ID は
`GET {base_url}/models` で確認できます。`[provider.opencode]`
で個別に上書きすることもできます。下記の設定例を参照してください。

**`strata`** は、自分のプロバイダと同じ仕組みで組み上げられ、Strata ローカル推論エンジン
(github.com/Niko1221/Strata — 自分の PC 上で動く OpenAI 互換サーバ)のデフォルト値を
埋めたものです。`kind = "strata"` だけで接続できます — `base_url`
(`http://127.0.0.1:8080/v1`) と `model`(`strata`)は自動設定され、**API キーは
設定されません**: ループバックのエンドポイントはキーを要求しないため、
**`Authorization` ヘッダーは一切送信されません**。プロバイダの表示は常に
**`strata`** です — 起動バナー、`agent-cli providers`、プロバイダ
エラーのいずれでも、載っている codex ワイヤではなく `strata` と表示されます。
非ループバックホストにキー付きで公開した Strata には、自分の `api_key_env`
を渡します。`[provider.strata]` で各フィールドを上書きすることもできます。
[`doc/providers/strata.md`](doc/providers/strata.md) を参照してください。

**`maya`** は、Strata から出発したローカル推論エンジン Project Maya
(github.com/mw00/project-maya) に接続します。`kind = "maya"` だけで使えます:
`base_url` は `http://127.0.0.1:8080/v1`、`model` は `maya` で、`api_key_env` を
設定しない限り `Authorization` ヘッダーは送信されません。ポートは Strata と同じ
です。両方を動かす場合は、どちらかを別のポートにしてください。
[`doc/providers/maya.md`](doc/providers/maya.md) を参照してください。

**`coralbricks`** は、[CoralBricks](https://www.coralbricks.ai) のホスト型サービスに
接続します。`kind = "coralbricks"` と環境変数 `CORALBRICKS_API_KEY` を設定してください。
変数がない場合、バックエンドは起動しません。**プロンプトは第三者に送信され、課金
されます。** CoralBricks のドキュメントでは、この変数は `CORAL_API_KEY` と呼ばれて
います。すでにそちらを設定している場合は、`[provider.coralbricks]` に
`api_key_env = "CORAL_API_KEY"` と書いてください。
[`doc/providers/coralbricks.md`](doc/providers/coralbricks.md) を参照してください。

**`claude-cli`** は、マシンにインストール済みの Claude Code CLI を子プロセスとして
起動し、プロバイダー抽象に適合させます。`agent-cli` の REPL・ペルソナ・
エージェント間 IPC・ログ・カスタムスラッシュコマンドが、そのまま Claude Code を
包む形になります。API キーは不要で、Claude Code 自身の認証をそのまま使います:

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
mode      = "delegation"   # Claude Code 自身がツールを実行（デフォルト）
transport = "stream"       # トークン単位のストリーミング（デフォルト）
```

先に把握しておくべき点が 2 つあります。デフォルトの `delegation` モードでは
Claude Code が自身のツールを実行し、そこに agent-cli の承認プロンプトは関与しません。
また `gateway` モードでは、Claude Code は自身のツールなしで動作します。
どのモードでも双方向に JSON でやり取りし、プロンプトはプロセス一覧に表示されません。
[`doc/providers/claude-cli.md`](doc/providers/claude-cli.md) を参照してください。

必須の検証対象は `claude` と `ollama`（モデル `glm-5.3-flash:cloud`）です。

**`codex-cli`** は、マシンにインストール済みの OpenAI Codex CLI を子プロセスとして
起動し、`claude-cli` と同様にプロバイダー抽象に適合させます。ツールは Codex が自身の
サンドボックス内で実行し、会話は Codex 自身のスレッドに保持されます。認証も Codex の
もの（ChatGPT ログインなど）を使うため、API キーは不要です。デフォルトでは
`codex app-server` を 1 つ常駐させ、双方向に JSON（JSON-RPC）でやり取りします。応答は
トークン単位で届きます。app-server は Codex 側で実験的機能とされています。
`transport = "items"` と書けば、ターンごとに `codex exec --json` を起動する方式に
戻せます。この方式では、メッセージが 1 件ずつまとまって届きます。`"oneshot"` も同じ
方式ですが、最後のメッセージだけをターンの終わりに表示します。
`approval_policy` を設定しない限り、Codex は承認を求めません。設定した場合も回答できる
相手がいないため、Codex からの要求は拒否されます。Codex が実行中のシェルコマンドは、
キャンセルしたあとや agent-cli の終了後も動き続けることがあります。ゲートウェイモードと
システムプロンプトの設定はありません（ペルソナは最初のプロンプトの前に付けて送ります）。
[`doc/providers/codex-cli.md`](doc/providers/codex-cli.md) を参照してください。

```toml
[provider]
kind = "codex-cli"

[provider.codex-cli]
transport = "app-server"       # 双方向の JSON（デフォルト）| "items" | "oneshot"
session   = "persistent"       # 会話は Codex 自身のスレッドに保持される
sandbox   = "workspace-write"  # Codex 自身のデフォルトは read-only
```

**Claude Code と Codex は、agent-cli のツールを呼び出せます。** 対話式の起動では、
デフォルトで `send_to`・`list_agents`・`stop_agent` の 3 つを使い、ほかのエージェントと
やり取りできます。
呼び出しは agent-cli 自身が、`[permissions]` と承認に従って実行します。各バックエンドの
セクションの `agent_tools` で、ほかのツールも指定できます（`"mcp"` は `[mcp]` サーバーの
全ツール、`"all"` はすべてのツール、`[]` はツールなし）。パイプ入力、`one-shot`、`serve`、
切り離されたエージェントでは、`agent_tools` を書かない限り何も提供されません。パイプ入力では
スクリプトの次の行が確認への回答として読み取られ、`serve` と `one-shot` では確認なしで
実行されてしまうためです。`serve` エージェントのグループがモデルを通じて互いにやり取りするには、
このキーが必要です。`gateway` モードと `tools = []` でも、キーを書かなければ何も提供されません。
`codex-cli` の `"items"` と `"oneshot"` では使えません。
注意点が 2 つあります。これらのツールは **Codex のサンドボックスの外**で動作します。
また、Codex では実験的とされ、Claude Code では十分に文書化されていないインターフェースを
利用しています。使わない場合は `agent_tools = []` と書いてください。詳細は
[`doc/tools.md`](doc/tools.md#tools-of-agent-cli-in-claude-code-and-codex) を参照してください。

| 機能 | claude | claude-cli | codex | codex-cli | strata | maya | coralbricks | ollama | opencode | llama.cpp |
|------------|--------|-------------|-------|------------|--------|------|-------------|--------|----------|-----------|
| ストリーミング | ✓ | ✓（`transport = "stream"`） | ✓ | ✓（トークン差分。`items` はメッセージ単位、`oneshot` は非対応） | ✓ | ✓ | ✓ | ✓ | ✓（クラウド SSE / ローカルはバッファ） | ✓ |
| ツール使用 | ✓ | ✓ delegation モード（Claude Code **内部**で実行。`agent_tools` のツールは agent-cli が実行） | ✓（function calling） | ✓ delegation — Codex **内部**で実行（`agent_tools` のツールは agent-cli が実行） | ✓（function calling） | ✓（function calling、モデル依存） | ✓（function calling、モデル依存） | ✓（モデル依存） | ✓ クラウド / ✗ ローカル (v1) | ✓（サーバービルド依存） |
| 思考 | ✓ (`thinking_delta`) | ✓（`transport = "stream"`） | ✗ | ✗ | ✗ | ✗ | ✗ | ✓（モデル依存, `message.thinking`） | ✓ クラウド（モデル依存）/ ✗ ローカル | ✗ |

`opencode-go` の機能は `opencode`（クラウドモード）と同じです。設定のショートカットであり、別のバックエンドではありません。

## インストール

### ワンライナー

```bash
curl -fsSL https://raw.githubusercontent.com/aquaxis/agent-cli/main/install.sh | sh
```

### `install.sh` の動作

- 対象は Linux（x86_64 / aarch64）。他のプラットフォームはエラーで早期終了します。
- デフォルトのインストール先: `$HOME/.local/bin/agent-cli`。
- `agent-cli` リポジトリ内部から実行された場合はローカルソースをビルドし、そうでなければ `AGENT_CLI_REPO` を `git clone` してビルドします。
- 既存のバイナリは上書きされます。`~/.config/agent-cli/config.toml` はそのまま残ります。

| 変数 | デフォルト | 用途 |
|----------|---------|---------|
| `AGENT_CLI_REPO` | GitHub のソースリポジトリ | クローン元 |
| `AGENT_CLI_REF` | `main` | ブランチ / タグ / コミット |
| `AGENT_CLI_PREFIX` | `$HOME/.local` | インストール先プレフィックス |
| `AGENT_CLI_INSTALL_FORCE` | （未設定） | `1` を設定すると上書き通知を抑制 |

### ソースからビルド

```bash
git clone https://github.com/aquaxis/agent-cli.git
cd agent-cli
cargo install --path . --root "$HOME/.local"
```

## クイックスタート

```bash
# 1. デフォルト設定を作成します。既存のファイルは変更されません。
agent-cli setup
# => ~/.config/agent-cli/config.toml

# 2. この設定は `claude-cli` を選択します。インストール済みの Claude Code を駆動するため、
#    API キーは不要です。Claude Code をインストールし、一度ログインしてください。
claude                          # 求められたらログインし、/exit で終了
agent-cli doctor                # Claude Code が見つかるかを確認（ログイン状態は確認しません）
# 別のプロバイダーを使う場合は、設定の `kind` を変更するか、下記の --provider を使います。
agent-cli config edit

# 3. REPL を起動します（引数なしは `agent-cli run` と等価）。
agent-cli                       # 設定の provider.kind を使用
# または
export ANTHROPIC_API_KEY=sk-ant-...
agent-cli run --provider claude # 今回だけ別のものを使用（Anthropic API）

# 4. 別のターミナルで Ollama を使う 2 つ目のエージェントを起動します。
agent-cli run --provider ollama --model glm-5.3-flash:cloud --name bob

# 5. 1 つ目のセッションからプロンプトを送ります。
> /list
> /send bob "hello from claude side"

# 6. REPL を終了します。
> /quit       # /exit, Ctrl+D, Ctrl+C でも可
```

対話セッションは必須ではありません。コマンドラインだけで質問と応答を完結させられます:

```bash
# 質問をパイプで渡すと、応答が表示され EOF でプロセスが終了します。
echo "Rust の所有権を 3 行で説明して" | agent-cli run

# 無人実行でツールも使わせる場合。このオプションは agent-cli のツールが対象です。
# Claude Code（claude-cli）は自身の `permission_mode` と `allowed_tools` に従います。
echo "src 配下の .rs ファイル数を bash で数えて" | agent-cli run --provider claude --auto-approve-tools

# 稼働中のエージェントに問い合わせ、応答テキストだけを受け取る場合。
agent-cli ask bob "現在の設計上のリスクをまとめて"
```

適用されるルール（1 行 1 プロンプト、承認の扱い、出力の構成）は [`doc/usage.md`](doc/usage.md) の "Non-interactive / Scripted Use" を参照してください。

## 設定

設定ファイルは TOML です。解決順序:

1. `--config <path>`（明示指定、複数指定可）
2. `AGENT_CLI_CONFIG` 環境変数
3. プロジェクトローカル `./.agent-cli/config.toml`（存在する場合のみ使用）
4. デフォルト `~/.config/agent-cli/config.toml`

1 または 2 を指定すると、ほかはすべて置き換えられます。どちらもなければ 4 を土台とし、3 をキー単位で上書きします。

明示指定したパスは存在している必要があります（自動生成しません）。カレントディレクトリに `.agent-cli/config.toml` があれば自動的に使用されます（自動生成はされず、親ディレクトリは辿らずカレントディレクトリのみを確認します）。デフォルトパスは、プロジェクトローカルの設定もない場合に限り、初回起動時に適切なテンプレートを自動生成します。まだ何もなければ、プロジェクトローカルの設定があっても `agent-cli setup` で作成できます。全セクションにコメントを付けた雛形として [`example/config.example.toml`](example/config.example.toml) も利用できます。この雛形は、自動生成される設定と同じく、インストール済みの Claude Code を必要とする `claude-cli` を選択します。自動生成される設定と異なり、`auto_approve_tools` と `spawn` ツールを有効にしているため、ツールは確認なしで実行されます。

`[provider] kind` でアクティブなバックエンドを選択します。埋める必要があるのはそのバックエンドの `[provider.*]` テーブルだけですが、複数のテーブルを 1 つのファイルに残しておき、`kind`（または `--provider`）で切り替えることもできます。

### バックエンド別の設定例

**claude** — Anthropic Claude (Messages, SSE):

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env  = "ANTHROPIC_API_KEY"  # シークレットを保持する環境変数名
model        = "claude-opus-5-5"
base_url     = "https://api.anthropic.com"   # 通常はそのまま
thinking     = true                          # 思考ブロックを有効化
# max_tokens   = 32000                        # 1 回の回答の最大出力トークン数
# prompt_cache = true                         # オプトイン: Anthropic プロンプトキャッシュ
```

**claude-cli** — ローカルにインストール済みの Claude Code CLI を子プロセスとして駆動します。API キーは不要で、Claude Code 自身の認証を使います。以下のキーはすべて任意です:

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
bin       = "claude"       # 実行ファイル名（PATH から解決）またはフルパス
model     = "opus"       # --model。省略時は Claude Code 自身のデフォルト
mode      = "delegation"   # "delegation"（Claude Code 側のツール）| "gateway"（Claude Code のツールなし）
transport = "stream"       # "stream"（トークンストリーミング）| "oneshot"
session   = "persistent"   # "persistent" | "ephemeral"（delegation のみ）
turn_timeout_secs = 900
# tools           = ["Bash", "Read"]
# agent_tools     = ["send_to", "list_agents", "stop_agent"]  # agent-cli のツール（このデフォルトは対話式の起動のみ）
# permission_mode = "auto"
# max_budget_usd  = 1.0
```

**codex** — OpenAI Chat Completions (SSE, function calling)。`kind = "codex"` は内部名であり、OpenAI のレガシー Codex モデルを指すものではありません。`base_url` は OpenAI 互換ゲートウェイ / Azure OpenAI でも動作します:

```toml
[provider]
kind = "codex"

[provider.codex]
api_key_env = "OPENAI_API_KEY"
model       = "gpt-5.6-terra"
base_url    = "https://api.openai.com/v1"
```

**ollama** — ローカルまたはクラウドの Ollama `/api/chat` (NDJSON)。API キー不要:

```toml
[provider]
kind = "ollama"

[provider.ollama]
model    = "glm-5.3-flash:cloud"
base_url = "http://127.0.0.1:11434"
```

**opencode** — ローカルモードは稼働中の `opencode serve` に接続（キー不要）。API キーが解決されると自動的にクラウドモード（OpenCode Zen）に切り替わります:

```toml
[provider]
kind = "opencode"

# ローカルモード（デフォルト）: 稼働中の `opencode serve`、キー不要。
[provider.opencode]
base_url = "http://127.0.0.1:4096"
model    = "claude-sonnet-5-5"
# persistent_session = true   # オプトイン（ローカルのみ）: 1 つのサーバーセッションを再利用

# クラウドモード（OpenCode Zen）: api_key_env を設定すると、その存在でクラウドに切り替わります。
# base_url    = "https://opencode.ai/zen/v1"
# api_key_env = "OPENCODE_API_KEY"
# api         = "anthropic"   # クラウドのワイヤ形式: "openai"（デフォルト）| "anthropic"
#                             # 対応する base_url（例: .../zen/go/v1）と組み合わせる
```

**opencode-go** — OpenCode Go クラウドの便利な kind。`base_url`、`api`、`model` が自動設定されます:

```toml
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "OPENCODE_API_KEY"   # 必須フィールドはこれだけ
# base_url、api、model は自動設定; 必要に応じて [provider.opencode] で上書き可能
```

**llama.cpp** — `llama-server` の OpenAI 互換 `/v1/chat/completions`。TOML キーにドットを含むため `"llama.cpp"` を引用符で囲みます。自分のプロバイダと同じ仕組みで、種類ごとのデフォルトが組み込まれます。サンプリングのパラメータは `llama-cli` のフラグに対応しており、すべて省略可能です（省略すると → サーバー自身のデフォルト）。同じキーは `api = "openai"` の `[provider.<name>]` セクションでも使えます:

```toml
[provider]
kind = "llama.cpp"

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"
# api_key_env = "LLAMACPP_API_KEY"   # 任意; Bearer 認証ビルドのみ
# max_tokens     = 1024   # -n / --n-predict : 生成する最大トークン数
# temperature    = 0.2    # --temp
# top_k          = 80     # --top-k
# top_p          = 0.95   # --top-p
# min_p          = 0.05   # --min-p
# repeat_penalty = 1.05   # --repeat-penalty
# repeat_last_n  = 64     # --repeat-last-n
# seed           = 0      # --seed
```

### 自分のプロバイダ

`[provider]` の下で上の 11 種のどれでもない名前のセクションが `api` キーを
持っていれば、それは自分のプロバイダになります。プログラム側の対応は不要で、
話せる 2 つのワイヤは組み込みのバックエンドがすでに使っているものです:

```toml
[provider]
kind = "acme"          # または: agent-cli --provider acme

[provider.acme]
model       = "some-model"
base_url    = "https://example.invalid/v1"
api         = "openai"        # "openai" = Chat Completions、"anthropic" = Messages
api_key_env = "ACME_API_KEY"  # "openai" では任意、"anthropic" では必須
```

`model` と `base_url` は必須で、`api` は `"openai"` か `"anthropic"` でなければ
なりません。自分のプロバイダのセクションに組み込みのデフォルトはなく、不足や誤りは
セクション名つきのエラーで起動を止めます（`[provider.acme] missing key "model"`、
`[provider.acme] api "grpc" is not "openai" or "anthropic"`。ただし `strata`、
`maya`、`coralbricks`、`llama.cpp` の 4 種は同じコードで組み立てられ、
デフォルトを持ちます）。`api_key_env`
がなければ、`"openai"` のワイヤはキーを送らず、`"anthropic"` のものは起動に
失敗します。`api` を含まないセクションはこれまでどおり保持され、何の効果も
ありません。自動生成される設定と
[`example/config.example.toml`](example/config.example.toml)
には、コメントアウトされた `[provider.example]` の形で例が載っています。
詳しくは [`doc/config.md`](doc/config.md#a-provider-of-your-own-configured-providers) を参照。

### オプトインのコンテキスト効率化機能

すべてデフォルト OFF。すべてのフラグが OFF のとき、リクエストボディと履歴処理はバイト単位で従来どおりです。[`doc/config.md`](doc/config.md) §11 を参照。

```toml
[provider.claude]
prompt_cache = true              # Anthropic プロンプトキャッシュ（system + tools + 末尾）

[provider.opencode]
persistent_session = true        # ローカル OpenCode セッションをターン間で再利用

[history]
enabled            = true        # 予算超過時に古いターンを要約してから破棄
max_context_tokens = 24000
keep_recent_turns  = 6
```

複数のプロファイルを並行実行するには、各インスタンスを個別の `--config` ファイルに向けてください。互いをピアとして検出させたい場合は `[runtime] registry_dir` を共有します。

`agent-cli config path` は、現在有効な解決済みの設定ファイルを表示します。プロバイダーの HTTP エラーメッセージにも解決済みの `config` 行が含まれるため、`~/.local/config/...` と `~/.config/...` の取り違えを即座に判別できます。

完全なリファレンスは [`doc/config.md`](doc/config.md)、よくある失敗モードは [`doc/troubleshooting.md`](doc/troubleshooting.md) を参照してください。

## サブコマンド

| コマンド | 用途 |
|---------|---------|
| `agent-cli run` | REPL を起動（端末ではサブエージェントがプロンプトに回答） |
| `agent-cli spawn [...]` | 起動元より長く生きるデタッチドなヘッドレスピアを作成（`run` と同じオプション） |
| `agent-cli stop <peer>` | 稼働中のピア（id または名前）を停止。IPC 経由の穏当なシャットダウン、失敗時は `SIGTERM` にフォールバック |
| `agent-cli serve [...]` | ヘッドレス実行（登録 + ピアへの応答のみ、REPL なし）。`spawn` が起動する対象 |
| `agent-cli one-shot <prompt>` | 1 つのプロンプトを最後まで実行し、回答を表示して終了。REPL なし、他のエージェントからは利用不可（`--quiet` で回答のみ） |
| `agent-cli list [--group <id>]` | 稼働中のピアを一覧表示（`GROUP` 列付き。`--group` で 1 グループに絞り込み） |
| `agent-cli groups` | 稼働中のグループを検出して一覧表示（メンバー数付き） |
| `agent-cli send <peer> <text>` | ピアにワンショットのプロンプトを送信（応答は待ちません） |
| `agent-cli ask <peer> <text> [--timeout <secs>]` | ピアにプロンプトを送り、応答を待って表示（デフォルト 120 秒）。ターンが失敗または取り消された場合はエラー |
| `agent-cli providers` | バックエンドの状態を表示 |
| `agent-cli doctor` | 設定 / API キー / 接続性 / レジストリ / `bash` を健全性チェック |
| `agent-cli update [--check] [--force] [--yes] [--ref <ref>]` | `main`（または `--ref`）から再ビルドして置き換え（`cargo` でソースビルド） |
| `agent-cli setup` | `~/.config/agent-cli/config.toml` がなければ、デフォルト値で作成 |
| `agent-cli config show` | 現在の設定を表示 |
| `agent-cli config edit` | `$EDITOR` で設定を開く |
| `agent-cli config path` | 解決済みの設定パスを表示 |
| `agent-cli mcp list` | 設定済みの MCP サーバーへ接続し、ツール一覧を表示 |
| `agent-cli --setup-aiprj[=DIR]` | ディレクトリに aiprj をセットアップ。サブコマンドではなくオプション。[aiprj のセットアップ](#aiprj-のセットアップ) を参照 |

`agent-cli run` 内の REPL コマンド:

| コマンド | 用途 |
|---------|---------|
| `/list` | 稼働中のピアを一覧表示 |
| `/send [--report&#124;--ask] <peer> <text>` | ピアに送信: プロンプト（既定）、ターンなしで会話に追加されるレポート、回答を待つ ask。ピアが拒否した場合はその旨を表示 |
| `/spawn [name] [provider]` | このセッションより長く生きるデタッチドなピアを作成。作業が終わると自動的に終了する。ツールを自動承認し、このセッションのサブエージェントには含まれない |
| `/stop <peer>` | 稼働中のピア（id または名前）を停止。デタッチドエージェントとサブエージェントも対象 |
| `/background`, `/bg` | 現在は不要: プロンプトはすでにサブエージェントで実行される |
| `/tools` | 有効なツールと、各サブエージェントが接続する MCP サーバーを一覧表示 |
| `/persona` | このエージェントのペルソナを表示（ロール / スキル / ソースパス） |
| `/reload-persona` | 先に入力したプロンプトの完了後にペルソナファイルを再読み込み。新しいサブエージェントがそのペルソナで起動し、会話を引き継ぐ |
| `/peer <id_or_name>` | ピアのペルソナ概要を表示 |
| `/history [n]` | 直近 n 件（デフォルト 20）のユーザー入力を表示 |
| `/clear`, `/reset` | 先に入力したプロンプトの完了後に会話を消去し、サブエージェントを終了（ペルソナは保持） |
| `/cancel` | 待機中のプロンプトを破棄し、最後に入力した実行中のプロンプトを取り消す（`Esc` と同じ） |
| `/auto [on\|off\|status]` | 実行中にツール承認スキップを切り替え。作業中のサブエージェントにも適用 |
| `/permissions` | 有効な設定ファイル、統合後の `[permissions]` ルール、実効 `default_mode`、警告を表示 |
| `/commands` | カスタムスラッシュコマンドを一覧表示（名前 / 先頭行 / ファイルパス） |
| `/reload-commands` | カスタムコマンドのディレクトリを再スキャン |
| `/help` | ヘルプを表示 |
| `/quit`, `/exit` | 終了（完全なエイリアス） |

ユーザープロンプトと実行したスラッシュコマンドは `<runtime.log_dir>/history.txt`（直近 200 件）に永続化され、次回起動時に再読み込みされます（`/quit` と `/exit` は除外）。詳細は [`doc/usage.md`](doc/usage.md) を参照してください。

### メインエージェントとサブエージェント

`agent-cli`（または `agent-cli run`）を端末で起動した場合、入力先のエージェントは
自分では回答しません。プロンプトごとに別プロセスの**サブエージェント**へ作業を渡し、
回答がそろった時点で表示します:

```text
[answer] sub-7f3a-1 · 12.4s · parser.rs の失敗しているテストを直して
テストが失敗していた原因は …
```

- 手の空いたサブエージェントがあれば再利用し、なければ `[spawn] max_children`
  （デフォルト 4、`0` は `1` として扱う）まで新しく起動します。それを超えた
  プロンプトは待機します（`[queued] …`）。
- サブエージェントには、まだ知らない部分の会話がプロンプトと一緒に渡されます。
  上限は `[history] max_context_tokens` です。
- **前の回答を踏まえたプロンプトは、その回答が届いてから入力してください。**
  届く前に入力すると、その回答を知らないサブエージェントに渡されます。
- ツール呼び出しは手元のプロンプトで承認します:
  `[tool approval] <サブエージェント> <tool> <args>`。その前に、メインエージェントの
  `[permissions]` ルールと `/auto` が判定します。
- 生成途中の文章、思考、ツール結果は表示されません。すべての記録は
  サブエージェントの会話ログにあります。
- サブエージェントは同じディレクトリで作業します。同時に動く 2 つが互いの編集を
  上書きすることがあります。`[spawn] max_children = 1` にすると、プロンプトは
  1 つずつ順に実行されます。また、サブエージェントが増えるとモデルの呼び出しと
  MCP 接続も増えます。
- 取り消すと、`bash` が実行中のコマンドも終了します。それまでの変更は元に戻りません。
- セッションを終了すると、サブエージェントも終了します。

パイプ入力、`one-shot`、`serve`、`spawn` で作成したエージェントはサブエージェントを
使わず、そのプロセス自身が回答します。詳細は
[`doc/usage.md`](doc/usage.md#main-agent-and-sub-agents) を参照してください。

### デタッチドエージェント

`agent-cli spawn` は、2 つ目のターミナルを開かずにピアを作成します。子プロセスは
独自セッションでヘッドレスに動作し、起動元に依存しません。起動元の終了・`Ctrl+C`・
端末切断のいずれでも生き残ります:

```bash
agent-cli spawn --name worker      # デタッチドなヘッドレスピアを起動
agent-cli list                     # `worker` は通常のピアとして登録される
agent-cli ask worker "..."         # 通常どおり送受信（send / ask / send_to ツール）
agent-cli stop worker              # 穏当にシャットダウンを要求
```

子プロセスは起動元の設定ファイル（したがって同じ `[runtime] registry_dir`）を
引き継ぐため、直ちに検出可能です。y/N 承認を答えるコンソールを持たないため、
ヘッドレスエージェントはツール実行を自動承認します。REPL 内では同じ操作が
`/spawn [name] [provider]` と `/stop <peer>` として利用できます。詳細は
[`doc/usage.md`](doc/usage.md) の "Detached agents" を参照してください。

### グループ

**グループ**は、まとめて起動したエージェント群が共有する識別子で、コホート全体を
ひと目で認識できるようにします。`--group <id>`（または `[runtime] group` 設定キー）
で付与します。デタッチドな子は起動元のグループを自動的に引き継ぐため、id はルートで
一度だけ指定すれば済みます:

```bash
agent-cli spawn --group team --name lead     # グループ付きのデタッチドピア
agent-cli spawn --group team --name helper    # 何も指定し直さず同じグループを継承
agent-cli list --group team                   # team のメンバーだけ（GROUP 列）
agent-cli groups                              # team  2  lead, helper
```

`agent-cli groups` はライブなレジストリを走査し、稼働中の各グループをメンバー数
付きで一覧表示します（グループなしのエージェントは `-` バケットにまとめられます）。
グループは起動時に固定されます。詳細は [`doc/usage.md`](doc/usage.md) の "Groups"
を参照してください。

### アップデート

`agent-cli update` は、インストール済みの agent-cli をリポジトリから再ビルドします。
agent-cli はビルド済みバイナリを配布しておらず（インストールはソースビルド）、
アップデートも同様です: `cargo install --git … --branch main` を実行中バイナリの
インストール先へ実行し、新しい `--version` を検証します。
Rust ツールチェーン（`cargo`）が必要で、Linux 専用です。

```bash
agent-cli update --check       # 現在と最新リリースを報告。変更しない
agent-cli update               # 確認のうえ main から再ビルドして置き換え
agent-cli update --yes         # 確認プロンプトをスキップ
agent-cli update --ref v0.11.0 # 特定のタグ（または別ブランチ）からビルド
```

`--ref` を指定しない場合は **`main`** からビルドします。オプションなしの
`agent-cli update` は `agent-cli update --ref main` と同等です。

詳細は [`doc/usage.md`](doc/usage.md) の "Updating" を参照してください。

### aiprj のセットアップ

[aiprj](https://github.com/aquaxis/aiprj) は、AI 支援開発のためのルールと、`/setup_ai`
や `/ai` などのコマンドをプロジェクトに追加します。

```bash
agent-cli --setup-aiprj            # カレントディレクトリに
agent-cli --setup-aiprj=my-project # 別のディレクトリに（等号は必須）
```

- aiprj のインストーラーを `main` ブランチからダウンロードして実行します。署名の検証は
  行いません。`curl` と `tar` が必要です。
- `.agent-cli/config.toml` と `.claude/settings.json` を置き換えます。どちらかがすでに
  存在する場合は、先に確認します。
- **インストールされる `.agent-cli/config.toml` は、そのディレクトリでツール呼び出しの
  自動承認と `spawn` ツールを有効にします。**
- このファイルに `[provider]` はありません。ユーザー自身の設定から読み込まれます。まだ
  ない場合は `agent-cli setup` で作成してください。

削除方法を含む詳細は [`doc/usage.md`](doc/usage.md) の "Setting up aiprj" を参照してください。

### MCP サーバー

agent-cli は **Model Context Protocol (MCP) クライアント**として動作できます:
外部サーバーを `[[mcp.servers]]` に宣言すると、`run` / `serve` 時にそのツールが
（対話式の起動では各サブエージェントによって）検出され、（組み込みツールと並んで、同じ承認ゲートを通して）
`mcp__<server>__<tool>` としてエージェントに提供されます。サーバーへは **stdio**
（サブプロセス）または **http**（URL への Streamable HTTP）で接続します。消費する
のは MCP ツールのみで、Linux 専用です。

```toml
[[mcp.servers]]                 # stdio
name    = "filesystem"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]

[[mcp.servers]]                 # http (Streamable HTTP)
name      = "remote"
transport = "http"
url       = "https://example.com/mcp"
```

```bash
agent-cli mcp list   # 各サーバーへ接続してツールを一覧表示
```

起動やハンドシェイクに失敗したサーバーはログに記録されてスキップされ、起動を
中断させることはありません。詳細は [`doc/config.md`](doc/config.md) の "[mcp]" と
[`doc/usage.md`](doc/usage.md) の "MCP servers" を参照してください。

### ツール承認のスキップ

ツール呼び出しは、MCP のツールも含めてすべて、デフォルトで y/N の承認を求めます。承認をスキップする方法は 3 つあります:

| 方法 | 例 |
|--------|---------|
| 設定ファイル | `[runtime] auto_approve_tools = true` |
| CLI フラグ | `agent-cli run --auto-approve-tools` |
| REPL コマンド | `/auto on`（`/auto off` で承認モードに戻る、`/auto status` で現在値を表示） |

承認モードでは、各ツール要求が `[tool approval] <tool> <args>` と `approve? [y/N]:` を表示します。対話式の起動では、ツール名の前に要求元のサブエージェントの名前が付きます。受理されるのは `y` / `yes` のみで、それ以外は拒否として扱われます（対話式の起動では、空行の `Enter` は何もしません）。入力中の文字が回答として扱われないよう、確認はキー入力が 700 ミリ秒途切れてから表示されます。要求に含まれる制御文字や不可視文字は `\u{…}` と表示されます。

これは `agent-cli` 自身が実行するツールに対する仕組みで、Claude Code や Codex が
呼び出した場合（`agent_tools`）にも適用されます。この 2 つのプログラムが持つツールは
それぞれの内部で実行されるため、上記 3 つの方法はいずれも適用されません。`claude-cli` は
`permission_mode` / `tools` / `allowed_tools` / `disallowed_tools` で、`codex-cli` は
`sandbox` / `add_dir` / `approval_policy` で制御してください。

### カスタムスラッシュコマンド

`.agent-cli/commands/` にある `*.md` ファイルは、ファイル名（拡張子を除く）のスラッシュコマンドになります。`.agent-cli/commands/review.md` なら `/review` です。実行するとファイルの内容が展開され、ユーザープロンプトとしてエージェントに送信されます。

```markdown
<!-- .agent-cli/commands/review.md -->
以下のファイルをレビューし、深刻な問題を 3 つ挙げてください。

対象: $1
観点: $ARGUMENTS

@doc/tools.md
```

```text
> /review src/agent.rs security
```

| プレースホルダー | 展開結果 |
|-------------|-----------|
| `$ARGUMENTS` | コマンド名の後ろに入力した引数文字列全体 |
| `$1`, `$2`, … | 空白区切りの N 番目の引数。存在しない場合は空文字列 |
| `@<path>` | 対象ファイルの内容（読めない場合は `[error: cannot read @<path>]`） |

- 組み込みコマンドが優先されます。`help.md` を置いても `/help` は上書きされません。
- 前方一致するカスタムコマンドが 1 つだけならそのまま実行され、`[auto] /<入力> → /<解決後>` が表示されます。複数一致する場合は候補が一覧表示されます。
- `/commands` で読み込み済みのコマンドを一覧表示、`/reload-commands` で再起動せずに再スキャンできます。
- ディレクトリは `[runtime] commands_dir`（デフォルト `.agent-cli/commands`）で変更できます。存在しなくてもエラーにはなりません。

完全なリファレンスは [`doc/usage.md`](doc/usage.md) の "Custom Slash Commands" を参照してください。

### REPL の行編集

端末に接続されている場合、プロンプトはその場での行編集と履歴参照に対応します:

| キー | 動作 |
|-----|--------|
| `↑` / `↓` | 履歴を参照（最新より先に戻ると入力途中の内容が復元されます） |
| `←` / `→` | カーソルを1文字移動 |
| `Ctrl+A` / `Home`、`Ctrl+E` / `End` | 行頭 / 行末へ移動 |
| `Backspace` / `Delete` | カーソルの前 / 位置の文字を削除 |
| `Tab` | 入力中のスラッシュコマンドを補完 |
| `Enter` | 行を送信。プロンプトはすぐに次の入力を受け付ける |
| `Esc` | ログをスクロール中は元の表示へ復帰。承認プロンプトでは対象ツールを拒否し、要求元のサブエージェントのプロンプトを取り消す。`!` コマンドの実行中はそれを中断。サブエージェントがプロンプトを処理中なら、待機中のプロンプトを破棄し、最後に入力した実行中のプロンプトを取り消す。それ以外では履歴参照を抜ける、または行をクリア |
| `Ctrl+C` | 承認プロンプト、`!` コマンドの実行中、サブエージェントがプロンプトを処理中の場合は `Esc` と同じ。それ以外では行をクリアし、空行なら終了 |
| `Ctrl+D` | 空行で終了 |
| マウスホイール | プロンプト行を固定したままログをスクロール。スクロール中の最下行は反転表示の `Message below`（`[ui] mouse_scroll`） |
| マウスドラッグ | ログの範囲を選択し、離すとクリップボードへコピー（`[ui] mouse_select`）。`Shift` + ドラッグは端末側の選択 |

行が `/` で始まり空白を含まない間は、一致するコマンド名がプロンプトの**上の行**に一覧表示され、`Tab` でそこから補完できます。`!` で始まる行はモデルではなくシェルで実行されます。raw モードは TTY が必要で、パイプ入力では行単位の読み込みにフォールバックします（ツール、カスタムコマンド、ピア通信はそのまま動作します）。

### `[thinking]` 出力の抑制

`glm-5.3-flash:cloud` のような長考モデルは大量の思考テキストを出力します。対話式の起動では表示されませんが、パイプ入力では出力が `[thinking] ...` 行で埋め尽くされることがあります。表示量は `[ui] show_thinking` で制御します:

```toml
[ui]
show_thinking = "hidden"     # 完全に抑制
# show_thinking = "collapsed"  # デフォルト: 先頭 80 文字 + "..." を 1 行で
# show_thinking = "expanded"   # 全文
```

| 値 | 動作 |
|-------|----------|
| `"hidden"` | `[thinking]` を一切表示しない |
| `"collapsed"`（デフォルト） | 各思考デルタを「先頭 80 文字 + `...`」に切り詰め、複数行なら先頭行のみ表示 |
| `"expanded"` | 全文をそのまま表示 |

変更は次回の `agent-cli` 起動時に反映されます。詳細は [`doc/config.md`](doc/config.md) の「UI Display Mode」を参照してください。

### `[info] max tool-use iterations reached`

このメッセージは、AI が毎ラウンド `tool_use` 要求を出し続け、最終的なテキスト回答を生成しないままターンごとの反復上限に達したときに表示されます。暴走ループに対するガードです。

- 対話式の起動では、そのプロンプトが `[failed]` として、`max tool-use iterations reached` とそれまでにモデルが書いた内容とともに報告されます。パイプ入力では `[info]` 行として表示されます。`one-shot` では標準エラー出力にエラーを表示し、終了コード 1 で終了します。
- 会話は保持されるので、次のプロンプトで作業を続けられます。
- **設定で変更できる？** はい。`~/.config/agent-cli/config.toml` の `[runtime] max_tool_iterations` を編集して `agent-cli` を再起動してください（デフォルト `24`）。
- **「無制限」にできる？** 厳密に不可（暴走による課金 / GPU / 標準出力を防ぐため、真の無制限モードは意図的に提供していません）。型は `u32` なので実用上の最大は `u32::MAX = 4,294,967,295`（実質的に無制限）です。
- 推奨レンジ: 単純なチャット 4–8、設計してからデバッグするオーケストレーター 24–48、長時間の自律実験 64–256。
- 回避策: プロンプトを分割する、より具体的なゴールを与える、ペルソナの `denied_tools` で無関係なツールを除く、`/clear` してやり直す、`max_tool_iterations` を上げる。[`doc/troubleshooting.md`](doc/troubleshooting.md) と [`doc/config.md`](doc/config.md) を参照。

### 終了

以下のいずれでもプロセスは終了し、IPC ソケット（`<registry_dir>/<agent-id>.sock`）とレジストリのメタデータ（`<registry_dir>/<agent-id>.json`）を削除します。ストリーミング中やツール実行中でも動作します。実行中の作業がなければ約 1 秒以内に終了します。作業中のサブエージェントは 1 秒の猶予の後に強制終了され、処理中だったプロンプトは失われます。

| 方法 | アクション |
|--------|--------|
| REPL コマンド | `/quit` または `/exit` |
| EOF | `Ctrl+D`（stdin クローズ） |
| シグナル | `Ctrl+C`（作業中のプロンプトがなく空行のとき）、`kill <pid>`（SIGTERM）、または端末を閉じる（SIGHUP。`nohup` などで無視されている場合を除く） |

## 検証

```bash
# 自動テストスイート
cargo test

# フォーマット / Lint
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings

# 自己診断
agent-cli doctor

# スモークテスト（5 段階: provider OK / bash / IPC / 子プロセス / 子プロセスの AI 応答）
cargo test --test selftest -- --provider claude
cargo test --test selftest -- --provider ollama

# 半自動の受け入れシナリオ（環境変数の有無で PASS / SKIP / FAIL を集計）
scripts/manual_acceptance.sh
```

スモークテストは `agent-cli` のコマンドではなく、ソースツリーのプログラムです。チェックアウトが必要で、`cargo test` だけでは起動しません。インストール済みの `agent-cli` しかない場合は `agent-cli doctor` を使ってください。ステージ 1 は稼働中のバックエンドが必要で、料金が発生することがあります。動作するプロバイダーに加えて子プロセスの起動が必要なステージ 5 も同様です。ステージ 2–4（bash ツール、IPC 往復、子プロセス IPC）は外部依存なしで実行されます。`--bin <path>` を付けると、ビルドしたばかりのプログラムの代わりにインストール済みのものを検証します。`--config <path>` はその設定ファイルを指定します。

## ペルソナ

ペルソナファイル（YAML フロントマター付き Markdown）は、エージェントのロール、スキル、説明、許可/拒否ツール、モデル、temperature を定義します。例は [`example/agents/`](example/agents/) に同梱されています。

```bash
mkdir -p ~/.config/agent-cli/agents
cp example/agents/reviewer.md ~/.config/agent-cli/agents/alice.md
agent-cli run --name alice
# → <agents_dir>/alice.md が自動読み込みされます
```

解決順序: **`--persona <path>` → `[runtime] persona_file` → `<agents_dir>/<name>.md` → `.agent-cli/persona.md` → 組み込みデフォルト。**

プロジェクト自身が、そこで動くエージェントの役目を宣言できます。`.agent-cli/persona.md` にペルソナファイルを置けば、そのディレクトリで起動した agent-cli は — 対話・ヘッドレス・デタッチされた子プロセスのいずれでも — 組み込みデフォルトの代わりにそれを読み込みます。これは明示指定ではなく発見による解決です: ファイルが無いことはエラーになりませんが、存在して読み込めない場合はパスを示してエラーになります。実際に使われたファイルは起動時に報告され、`/persona` でも確認できます。

最小例:

```markdown
---
name: alice
role: code reviewer
skills: [Rust, security]
allowed_tools: [bash, read]
denied_tools:  [write]
---

You are a senior reviewer. Always propose minimal-diff fixes.
```

フロントマターの完全なリファレンス、検証ルール、運用シナリオは [`doc/personas.md`](doc/personas.md) を参照してください。

## ドキュメント

- [`doc/usage.md`](doc/usage.md) — CLI と REPL コマンドのリファレンス
- [`doc/config.md`](doc/config.md) — 設定の完全リファレンス（最も詳細）
- [`doc/personas.md`](doc/personas.md) — ペルソナのリファレンス（全フロントマターキー、運用シナリオ）
- [`doc/tools.md`](doc/tools.md) — 組み込みツールの仕様
- [`doc/architecture.md`](doc/architecture.md) — アーキテクチャ概要
- [`doc/troubleshooting.md`](doc/troubleshooting.md) — 既知の不具合と対処
- [`doc/providers/claude.md`](doc/providers/claude.md) / [`claude-cli.md`](doc/providers/claude-cli.md) / [`codex.md`](doc/providers/codex.md) / [`codex-cli.md`](doc/providers/codex-cli.md) / [`strata.md`](doc/providers/strata.md) / [`maya.md`](doc/providers/maya.md) / [`coralbricks.md`](doc/providers/coralbricks.md) / [`ollama.md`](doc/providers/ollama.md) / [`opencode.md`](doc/providers/opencode.md) / [`llamacpp.md`](doc/providers/llamacpp.md) — バックエンド別ガイド
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — 開発ガイド
- [`CHANGELOG.md`](CHANGELOG.md) — リリースノート

## ライセンス

MIT License. [`LICENSE.md`](LICENSE.md) を参照してください。

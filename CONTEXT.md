# EHT

デスクトップGUIアプリ。複数のコーディングエージェントSDK(Provider)を統一的に操作し、HTML生成・質問・Plan
Modeなどの独自UXをProviderを問わず提供する。

## Language

**Provider**: EHTが操作対象とする外部のコーディングエージェントSDK/CLI(Claude
Agent SDK, Pi, OMP, GitHub Copilot, Kimi Code CLI, Mastra Code, Cursor CLI,
Cline)。 _Avoid_: SDK, エージェント, ツール

**Adapter**:
1つのProviderをEHTのコアインターフェースに適合させる層。ToolSpecをそのProvider固有のカスタムツール登録形式へ変換し、Capability
Flagsを宣言する。 _Avoid_: プラグイン, コネクタ

**Session**:
1つの会話スレッド。生成時に選んだ1つのProviderに生涯固定され、そのProviderネイティブのオンディスク形式で永続化される。EHTとProvider純正CLIの双方から同一のSessionを再開できる。
_Avoid_: チャット, スレッド, 会話

**Workspace**:
EHTで開くプロジェクトフォルダ。Provider呼び出し時のcwdとして使われ、Sessionの保存先がProvider純正CLIと自然に一致する単位になる。
_Avoid_: プロジェクト, フォルダ

**Adapter Host**: 1つのProvider
Adapterを動かす子プロセス。メインプロセスとNDJSON-RPCで接続され、Provider
SDKの依存・クラッシュ・ランタイム差異を隔離する。 _Avoid_: ワーカー,
サブプロセス(一般語としてではなく、この概念を指すときは避ける)

**Session Status**: サイドバーに表示されるSessionの実行状態:
Running(実行中)/WaitingForInput(質問・承認待ち)/Idle(入力待ち)/Error(異常終了)。
_Avoid_: セッション状態(表記揺れ)

**ToolSpec**:
name/description/inputSchema/executeで構成される、EHT内で中立的に表現されたツール定義。Adapterがこれを各Providerのカスタムツール登録形式(ファクトリ関数呼び出し)へ変換する。
_Avoid_: カスタムツール

**Capability Flags**:
Adapterが宣言する、そのProviderが対応する機能の有無を表すフラグ集合(例:
supportsNativePlanMode, supportsMidSessionModelSwitch,
supportsPerToolDisable)。EHTのUI/Plan Modeロジックはこれを見て振る舞いを変える。
_Avoid_: フィーチャーフラグ

**Plan Mode**(EHT独自):
Providerネイティブの計画提示ツール(ExitPlanMode/submit_plan等)を必ずEHT独自のPlanツールに差し替える、Provider横断の計画UX。計画中は書き込み系ツールをtool
allowlistから動的に除外して強制する。個別tool除外が不可能なProviderでは、権限コールバック層での機械的denyにフォールバックする。
_Avoid_:
プランモード(表記揺れ)。Providerが持つ権限モードとしてのPlan/Actとは別概念なので混同しない。

**Magic Word**: Provider固有のプロンプト内キーワード(例: "ultracode",
"ultrathink", "orchestrate",
"workflowz")。ハードコードされたリストに基づき入力時に視覚的に強調表示される。設定では追加・変更できない。
_Avoid_: マジックキーワード, トリガーワード

**Grid Block**: HTML生成ツールに渡す1つのコンテンツ領域。開始座標(0-indexed,
左上原点)・横グリッド数・縦グリッド数・コンテンツタイプ・内容で構成される。
_Avoid_: セル, パネル

**Visibility Mode**: Tool
Call/ユーザー向け出力/思考の3カテゴリそれぞれに独立して設定できる表示制御の状態:
Hidden(非表示)/Rolling(最大行数超で折りたたみ、展開可能、ディスクには全量保存)/Full(全て表示)。
_Avoid_: 表示モード

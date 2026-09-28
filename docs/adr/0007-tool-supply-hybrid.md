# EHTツールの供給はネイティブAPI優先+共有MCPサーバのハイブリッド

EHT独自ツール(HTML生成/質問/Plan提示)は、Providerがネイティブなカスタムツール登録API(ファクトリ関数にexecuteを渡す形式)を持つ場合はそれを使い(in-process・承認スキップ・低遅延)、持たないProvider(Cline等、MCPのみ対応)には単一の「EHT
MCPサーバ」経由で同じToolSpecを供給する。全Provider共通のMCP一本化は、MCPツールに承認ゲートを挟むProviderがあるため採らなかった。質問ツールはユーザー回答まで数分ブロックするため、各Providerのツール実行タイムアウト耐性はPhase
0で検証する(MCP経路はprogress通知で延命可能)。

## Superseded

ADR-0015 replaces the former MCP-only delivery with SDK session tools; the
native-API-first hybrid no longer applies.

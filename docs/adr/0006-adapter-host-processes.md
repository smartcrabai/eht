# Provider Adapter は子プロセス(Adapter Host)に隔離する

各Provider
AdapterはEHTメインプロセス内ではなく、Providerごとの子プロセス(Adapter
Host)で動かし、メインプロセスとはNDJSON-RPCで接続する。UIへのストリーミングはDeno
Desktopの`bind()`がpush非対応のため、localhostのWebSocket(エフェメラルポート+認証トークン)で行う。単一プロセス案を退けた理由:
(1) 8SDKのnpm依存を同居させると依存衝突リスクがある、(2) Provider
SDKのクラッシュがアプリ全体を巻き込む、(3) Deno
node-compatで動かないSDKが判明した場合にそのAdapter
HostだけNode実行へ差し替えられる逃げ道を残せる。

## Superseded

ADR-0011 removes the Adapter and Adapter Host layers, and ADR-0010 replaces
WebSocket push with Tauri events.

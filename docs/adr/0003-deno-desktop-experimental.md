# アプリシェルにDeno Desktop(experimental)を採用

EHTのGUIシェルにDeno Desktop(Deno
2.9〜、2026年6月時点で公式にexperimental)を採用する。Tauri/Electron等の成熟した代替もある中でDeno
Desktopを選んだ理由は、単一のDenoランタイムでバックエンド(各Provider
SDKとの通信)とフロントエンド(webview)を統一でき、`Deno.BrowserWindow`/`bindings.<name>()`によるin-process呼び出しで実装がシンプルになるため。experimentalゆえの破壊的変更リスクは受容する。webviewバックエンドから開始し、解決不能な問題が出た場合のみcefへ切り替える。

## Superseded

ADR-0010 moves the app shell to Tauri v2. Deno Desktop is not adopted.

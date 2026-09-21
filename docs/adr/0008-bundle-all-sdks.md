# 全Provider SDKを配布バイナリに同梱する

規約レビューの結果、Cursorの`@cursor/sdk`はAll rights
reservedで再配布許諾の明文がなく(製品意図としては第三者組み込みを想定)、同梱はグレーと判定された。安全側の代替(初回利用時にnpmから取得)も検討したが、リスクを認識した上で全SDK同梱を選択した(ユーザー決定、2026-08-17)。同梱に伴う実装義務:
GitHub Copilot
CLI(SDKに自動バンドルされる)は無改変同梱・LICENSE.md/著作権表示の保持が再配布条件。Anthropicは同梱の明示禁止なし。問題が顕在化した場合のfallbackは初回取得方式への切替。

## Superseded

ADR-0011 eliminates the npm-based Provider SDKs that would have been bundled,
resolving the licensing risk covered by this ADR.

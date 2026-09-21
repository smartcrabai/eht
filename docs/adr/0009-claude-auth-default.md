# Claude Adapter の認証デフォルトはAPIキー

Anthropicは「第三者アプリがFree/Pro/Maxプランの認証情報経由でリクエストを中継すること」を許可しないと明文化している(2026年6月のAgent
SDK
credits課金分離は延期中だが方針文言は有効)。EHTはユーザーローカルのCLI認証をそのまま使う構成のためグレーゾーン側だが、全体配布アプリとしてデフォルトはAPIキー認証に倒し、サブスクOAuthはユーザーが明示的に選んだ場合のみ「Anthropicのポリシー変更で停止されうる」警告付きで許可する。

## Superseded

ADR-0011 and ADR-0014 make authentication a concern managed by jcode itself
under the user's own jcode login.

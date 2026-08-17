// ADR-0009: Claude adapter の認証デフォルトは API キー。
// Anthropic は第三者アプリが Free/Pro/Max プランの認証情報経由で
// リクエストを中継することを許可していないため、サブスク OAuth は
// ユーザーが明示的に承認した場合のみ警告付きで許可する。
import type { ClaudeAuthMethod } from "../types.ts";

/**
 * ADR-0009: OAuth 利用時のポリシー警告。
 * Anthropic が第三者アプリによる Free/Pro/Max 認証情報経由の中継を
 * 許可しないこと、およびポリシー変更で OAuth 利用が停止されうることを
 * ユーザーに伝える。
 */
export const OAUTH_POLICY_WARNING =
  "Anthropic は第三者アプリが Free/Pro/Max プランの認証情報経由で " +
  "リクエストを中継することを許可していません。サブスク OAuth での利用は " +
  "Anthropic のポリシー変更により停止される可能性があります。" +
  "続行する場合は、この警告を理解したうえで明示的にオプトインしてください。";

export interface ClaudeAuthConfig {
  /** 認証方式。省略時は常に "apiKey" (ADR-0009 デフォルト)。 */
  method?: ClaudeAuthMethod;
  /**
   * subscriptionOAuth を有効にするための明示的オプトイン。
   * ポリシー警告をユーザーが確認した場合のみ true を渡す。
   */
  oauthAcknowledged?: boolean;
}

export interface ClaudeAuthResult {
  method: ClaudeAuthMethod;
  /** 選択した認証方式に必要な環境変数 (undefined 値は除外)。 */
  env: Record<string, string>;
  /** OAuth 選択時のみ OAUTH_POLICY_WARNING。 */
  warning?: string;
}

/**
 * ADR-0009: 認証方式と環境変数を解決する。
 * - config なし (または method 省略) なら "apiKey"。
 *   ANTHROPIC_API_KEY が無ければ設定を促すエラーを投げる。
 * - method "subscriptionOAuth" は oauthAcknowledged === true の場合のみ
 *   尊重され、OAUTH_POLICY_WARNING を warning として返す。
 *   承認なしでは明示的オプトインを要求するエラーを投げる。
 * - apiKey 結果は ANTHROPIC_API_KEY を引き継ぎ、oauth 結果は
 *   ANTHROPIC_API_KEY を除去する (混在認証の防止)。
 */
export function resolveClaudeAuth(
  env: Record<string, string | undefined>,
  config: ClaudeAuthConfig = {},
): ClaudeAuthResult {
  const method = config.method ?? "apiKey";

  if (method === "apiKey") {
    const apiKey = env.ANTHROPIC_API_KEY;
    if (!apiKey) {
      throw new Error(
        "ANTHROPIC_API_KEY is not set. Set it in your environment " +
          "(e.g. export ANTHROPIC_API_KEY=sk-ant-...) to use the default " +
          "API-key authentication for Claude.",
      );
    }
    return { method, env: { ANTHROPIC_API_KEY: apiKey } };
  }

  // subscriptionOAuth: 明示的オプトインが無ければ拒否。
  if (config.oauthAcknowledged !== true) {
    throw new Error(
      "subscriptionOAuth requires explicit opt-in: pass " +
        "oauthAcknowledged: true only after the user accepts the policy " +
        "warning (OAUTH_POLICY_WARNING).",
    );
  }

  // ANTHROPIC_API_KEY を除去し、混在認証を防ぐ (ADR-0009)。
  const oauthEnv: Record<string, string> = {};
  for (const [key, value] of Object.entries(env)) {
    if (key === "ANTHROPIC_API_KEY") continue;
    if (value !== undefined) oauthEnv[key] = value;
  }

  return {
    method,
    env: oauthEnv,
    warning: OAUTH_POLICY_WARNING,
  };
}

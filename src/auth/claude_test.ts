// ADR-0009: Claude adapter authentication defaults to API key.
// Subscription OAuth is only honored on explicit user opt-in with the
// policy warning (Anthropic may suspend relaying via Free/Pro/Max creds).
import { assertEquals, assertStringIncludes, assertThrows } from "@std/assert";
import { OAUTH_POLICY_WARNING, resolveClaudeAuth } from "./claude.ts";

Deno.test("defaults to apiKey and passes ANTHROPIC_API_KEY through", () => {
  const result = resolveClaudeAuth({ ANTHROPIC_API_KEY: "sk-ant-test" });

  assertEquals(result.method, "apiKey");
  assertEquals(result.env, { ANTHROPIC_API_KEY: "sk-ant-test" });
  assertEquals(result.warning, undefined);
});

Deno.test("throws telling the user to set ANTHROPIC_API_KEY when missing", () => {
  assertThrows(
    () => resolveClaudeAuth({}),
    Error,
    "ANTHROPIC_API_KEY",
  );
});

Deno.test("subscriptionOAuth without acknowledgement throws requiring explicit opt-in", () => {
  assertThrows(
    () =>
      resolveClaudeAuth(
        { ANTHROPIC_API_KEY: "sk-ant-test" },
        { method: "subscriptionOAuth" },
      ),
    Error,
    "oauthAcknowledged",
  );
});

Deno.test("subscriptionOAuth with acknowledgement returns policy warning and strips the api key", () => {
  const result = resolveClaudeAuth(
    { ANTHROPIC_API_KEY: "sk-ant-test", CLAUDE_CODE_EXTRA: "keep" },
    { method: "subscriptionOAuth", oauthAcknowledged: true },
  );

  assertEquals(result.method, "subscriptionOAuth");
  assertEquals(result.warning, OAUTH_POLICY_WARNING);
  // Strips the API key to avoid accidental mixed auth (ADR-0009),
  // while other env entries still pass through.
  assertEquals(result.env.ANTHROPIC_API_KEY, undefined);
  assertEquals(result.env.CLAUDE_CODE_EXTRA, "keep");
});

Deno.test("default is still apiKey when both methods are possible", () => {
  const result = resolveClaudeAuth(
    { ANTHROPIC_API_KEY: "sk-ant-test" },
    { oauthAcknowledged: true },
  );

  // Acknowledging the OAuth policy alone must not flip the method;
  // the caller has to explicitly request subscriptionOAuth.
  assertEquals(result.method, "apiKey");
  assertEquals(result.env.ANTHROPIC_API_KEY, "sk-ant-test");
  assertEquals(result.warning, undefined);
});

Deno.test("policy warning states Anthropic policy and suspension risk", () => {
  assertStringIncludes(OAUTH_POLICY_WARNING, "Anthropic");
  assertStringIncludes(OAUTH_POLICY_WARNING, "Free");
  assertStringIncludes(OAUTH_POLICY_WARNING, "Pro");
  assertStringIncludes(OAUTH_POLICY_WARNING, "Max");
});

Deno.test("resolveClaudeAuth oauth skips undefined env values", () => {
  const result = resolveClaudeAuth(
    { ANTHROPIC_API_KEY: "sk", SOMETHING: undefined, OTHER: "1" },
    { method: "subscriptionOAuth", oauthAcknowledged: true },
  );
  assertEquals("SOMETHING" in result.env, false);
  assertEquals(result.env.OTHER, "1");
});

Deno.test("resolveClaudeAuth rejects an empty ANTHROPIC_API_KEY", () => {
  assertThrows(() => resolveClaudeAuth({ ANTHROPIC_API_KEY: "" }));
});

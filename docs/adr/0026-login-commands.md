# Login commands over jcode's official entry points

**Status: Accepted.**

`eht login`, `eht logout` and `eht auth status` let users sign in without
running jcode commands. jcode's credential store stays the only one
(ADR-0014), so existing logins keep working and every change is shared with
other tools that use it. EHT therefore confirms before replacing or removing a
credential, and treats an unreadable status as "logged in".

EHT uses only published entry points and leaves jcode unmodified:

- OAuth and device codes: the SDK's `AuthClient`, driving the same binary as
  the runtime (`EHT_JCODE_BINARY`).
- API keys: `JcodeClient::set_api_key`.
- Logout: the `Logout` runtime command (jcode 1.0.0+), run in a temporary
  session that is archived afterwards. Older runtimes answer
  `unknown_request`, which becomes an update hint for logout only.

Providers without such an entry point are refused with an explanation rather
than handled by editing jcode's files. `tests/formal/login.qnt` models the
states: a credential changes only through a confirmed login or logout.

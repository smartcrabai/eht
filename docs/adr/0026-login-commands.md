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

## `/login` in the terminal UI

`/login`, `/logout` and `/auth` run the same code as the commands: one set of
refusals, the confirm rule, key redaction, the browser and device flow, logout
and status. Only the way a flow talks to the user differs. Blocking calls run
on worker threads. `tests/formal/tui_login.qnt` models the screen: cancelling,
secrets, and a turn that keeps running.

The shape follows jcode's TUI (`/login` picker, `/login <provider>`,
`/logout [provider]`, `/auth`), with these departures:

- jcode takes the next composer submission as the code or key and masks it.
  EHT has its own hidden field and keeps the composer out of reach while a login
  is open, so a secret cannot enter the composer, its history or a prompt. An
  auth command whose argument it does not know is neither repeated nor kept in
  history. An unknown command, which may be a mistyped `/login`, is reported
  without its arguments and, if it has any, not kept in history.
- Cancel is Esc or Ctrl+C, as for EHT's other lists, not a `/cancel` command,
  and it never interrupts the turn.
- Replacing or removing a login asks `[y/N]`, as `eht login` does.
- Ctrl+Y copies the URL; nothing is put on the clipboard by itself.

A device-code login polls for the token from the start, so cancelling it says,
as `eht login` does, that the sign-in may already have been saved.

After a login from the TUI, EHT sends `notify_auth_changed`, so open Sessions
and the next `/model` list see the new credential.

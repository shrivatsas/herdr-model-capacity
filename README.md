# Herdr Model Capacity

A narrow, persistent [Herdr](https://herdr.dev/) pane showing current capacity
for explicitly configured billing accounts. It reports account quota and credit
headroom, not historical token usage or per-agent spend.

```text
Model Capacity

CLAUDE
───────────────────────────────────
Personal subscription
  5h           ███████████░░░░  72%  ↻ 2h12m
  7d           ███████░░░░░░░░  48%  ↻ 4d8h

CHATGPT / OPENAI
───────────────────────────────────
Work subscription
  7d           █████████████░░ 82%
```

Configured accounts remain visible when collection fails. A previous successful
value is marked stale with its age (for up to 24 hours); an account with no
usable cached value is shown as unavailable. A Claude or Codex account whose
login is conclusively gone (no credential, an expired Claude access token with
no usable refresh token or a refresh rejected with `invalid_grant`, or Codex
reporting no signed-in account) is shown as one dimmed "signed out" line in its
usual place, with the command to sign back in when space permits; it is not a
fault, so it carries no warning marker, clears any cached value, and never falls
back to stale quota.
Unknown and unsupported capacity is never rendered as zero.

## Architecture

Herdr owns the pane lifecycle, the explicit registry owns account identity, and
each provider's own CLI or credential store owns authentication. The plugin only
normalizes and renders.

```mermaid
flowchart TD
    A["<b>Herdr host</b><br/>actions · panes · keybindings"]

    A -->|"open-capacity action"| B["<b>bin/open-capacity.sh</b><br/>per-workspace toggle<br/>state file + lock file"]
    B -->|"plugin pane open / close"| A
    A -->|"pane entrypoint"| C["bin/run-capacity.sh"]
    C --> D["<b>bin/model-capacity</b><br/>Rust binary"]

    R["<b>model-capacity.json</b><br/>explicit account registry<br/>+ optional agent bindings"] --> D
    D <--> S["<b>plugin state dir</b><br/>account-&lt;sha256&gt;.json<br/>normalized cards, no secrets"]

    D --> E{"per account:<br/><b>provider</b>"}
    E -->|anthropic| F["Claude Code OAuth credential<br/>or macOS Keychain secretRef<br/>→ api.anthropic.com/api/oauth/usage"]
    E -->|antigravity| N["Antigravity local language server<br/>or Google OAuth Cloud Code API<br/>→ quota buckets + reset times"]
    E -->|openai| G["<b>codex app-server --stdio</b><br/>one CODEX_HOME per account<br/>account/read · account/rateLimits/read"]
    E -->|openrouter| H["openrouter.ai<br/>/api/v1/key + optional /api/v1/credits<br/>environment or macOS Keychain"]
    E -->|amp| I["<b>amp usage</b><br/>single CLI identity<br/>version-1 text parser"]
    E -->|commandcode| L["Command Code API<br/>subscription credits + rolling windows"]
    E -->|zen| M["OpenCode Zen API<br/>authenticated key check; balance unavailable"]

    F --> J
    N --> J
    G --> J
    H --> J
    I --> J["<b>normalize</b> → CapacityLimit<br/>quota percent · USD balance<br/>reset time · status"]

    J --> K["<b>render</b><br/>group by provider<br/>truncate to pane width"]
    K --> A
```

Credentials never enter the registry or the state cache. The registry holds
labels, config/home paths, environment-variable *names*, and Keychain
service/account *references* only.

## Refresh flow

Each account is collected independently (up to four refreshes at once), and a
failure degrades that one card rather than the pane. Completed results are
reassembled in configured order before rendering.

```mermaid
sequenceDiagram
    autonumber
    participant P as Pane process
    participant C as State cache
    participant X as Provider collector
    participant S as Provider / CLI

    P->>P: load model-capacity.json,<br/>validate + de-duplicate accounts

    loop up to four concurrent workers claim configured accounts
        P->>C: read cache keyed by sha256 of provider + accountId
        C-->>P: cached card + collector fingerprint

        alt fingerprint matches and age under refreshSeconds
            Note over P,C: reuse cached card, no network or CLI call
        else expired, fingerprint changed, or forced by [r]
            P->>X: collect(spec)
            X->>S: OAuth usage · rateLimits · amp usage · credits
            alt success
                S-->>X: provider payload
                X-->>P: normalized limits
                P->>C: atomic write (tmp file + rename)
            else signed out (conclusive)
                X-->>P: signed out + recovery hint
                P->>C: remove cached card
                Note over P: one dimmed signed-out line<br/>never stale or unavailable ⚠
            else failure or timeout
                S-->>X: error
                X-->>P: error
                Note over P: previous value ≤24h old → stale (age + ~)<br/>otherwise → unavailable ⚠<br/>never rendered as zero
            end
        end
    end

    P->>P: render grouped by provider, fit to terminal width
    Note over P: interactive pane — [r] forces a refresh<br/>any other key closes<br/>non-interactive mode prints once
```

The `collectorFingerprint` covers every input that changes what a collector
reads — config dir, `CODEX_HOME`, env-var names, Keychain reference, settings
path — so editing the registry invalidates that account's cache instead of
showing a value collected from a different source.

## Install and open

Requires Herdr 0.8.0 or newer, Rust/Cargo to build, Python 3 for pane
toggling, and a native SHA-256 utility: `sha256sum` on Linux or `shasum` on
macOS.

```bash
herdr plugin install shrivatsas/herdr-model-capacity
```

The default action toggles a non-focused split on the right. It records the
pane ID it opens in a per-workspace state file, closes that recorded pane if it
is still present, and otherwise opens one:

```bash
herdr plugin action invoke shrivatsa.model-capacity.open-capacity
```

The explicit placement actions replace an existing capacity pane cleanly, so
they can also switch orientation:

```bash
herdr plugin action invoke shrivatsa.model-capacity.open-capacity-right
herdr plugin action invoke shrivatsa.model-capacity.open-capacity-down
```

Herdr's pane-list response does not identify a plugin pane by plugin or
entrypoint. If Herdr opens a pane but omits its pane ID from the open response,
the script cannot safely discover or close that orphan later; it reports the
failure instead of guessing from unrelated panes. Close that pane in Herdr,
then invoke the action again.

Example keybindings:

```toml
[[keys.command]]
key = "prefix+u"
type = "plugin_action"
command = "shrivatsa.model-capacity.open-capacity"
description = "toggle model capacity"

[[keys.command]]
key = "prefix+shift+u"
type = "plugin_action"
command = "shrivatsa.model-capacity.open-capacity-down"
description = "move model capacity below"
```

## Configure an explicit account registry

Find the plugin config directory and create `model-capacity.json` there:

```bash
herdr plugin config-dir shrivatsa.model-capacity
```

There is deliberately no implicit account discovery. Labels and account
identity come only from this registry; CLI/harness credential discovery may be
used to help author it, but never defines dashboard accounts.

```json
{
  "refreshSeconds": 180,
  "warningPercent": 20,
  "criticalPercent": 10,
  "accounts": [
    {
      "provider": "openai",
      "accountId": "personal-chatgpt",
      "label": "Personal ChatGPT",
      "authType": "oauth",
      "source": "codex",
      "codexHome": "~/.codex-accounts/personal"
    },
    {
      "provider": "openai",
      "accountId": "work-chatgpt",
      "label": "Work ChatGPT",
      "authType": "oauth",
      "source": "codex",
      "codexHome": "~/.codex-accounts/work"
    },
    {
      "provider": "anthropic",
      "accountId": "work",
      "label": "Work",
      "authType": "oauth",
      "source": "claude-code",
      "allowKeychain": true
    },
    {
      "provider": "anthropic",
      "accountId": "personal",
      "label": "Personal",
      "authType": "oauth",
      "source": "claude-code",
      "configDir": "~/.claude-accounts/personal",
      "allowKeychain": true
    },
    {
      "provider": "anthropic",
      "accountId": "personal",
      "label": "Personal",
      "authType": "oauth",
      "source": "claude-code",
      "secretRef": {
        "kind": "macos-keychain",
        "service": "herdr-model-capacity-claude",
        "account": "personal"
      }
    },
    {
      "provider": "antigravity",
      "accountId": "google-ai-pro",
      "label": "Google AI Pro",
      "authType": "subscription"
    },
    {
      "provider": "openrouter",
      "accountId": "personal-openrouter",
      "label": "Personal OpenRouter",
      "authType": "api",
      "source": "openrouter",
      "managementSecretRef": {
        "kind": "macos-keychain",
        "service": "herdr-model-capacity-openrouter",
        "account": "management"
      }
    },
    {
      "provider": "amp",
      "accountId": "amp-billing",
      "label": "Amp billing",
      "authType": "cli",
      "source": "amp-cli"
    },
    {
      "provider": "commandcode",
      "accountId": "commandcode-personal",
      "label": "Command Code",
      "authType": "subscription",
      "tokenEnv": "COMMAND_CODE_API_KEY"
    },
    {
      "provider": "ultramarine",
      "accountId": "ultramarine-personal",
      "label": "Ultramarine",
      "authType": "api",
      "tokenEnv": "PAPERINSTRUMENTS_API_KEY"
    },
    {
      "provider": "zen",
      "accountId": "opencode-zen",
      "label": "OpenCode Zen",
      "authType": "api",
      "tokenEnv": "OPENCODE_API_KEY"
    }
  ]
}
```

`HERDR_CAPACITY_CONFIG` may override the config path.

### Optional agent linkage

The dashboard is account-only by default. To show an informational agent →
account section at the bottom, set `"showBindings": true` and add explicit
bindings:

```json
{
  "showBindings": true,
  "bindings": [
    {
      "agent": "pi",
      "provider": "anthropic",
      "accountId": "personal-claude"
    }
  ]
}
```

Bindings never create or rename billing accounts. Dynamic Amp routing is not
guessed. An Amp billing account (`"provider": "amp"`) is independent of an
optional Amp agent binding; configuring one does not create the other.

## Provider collection and limitations

### Antigravity / Google AI

Antigravity and Google AI Pro/Ultra subscription capacity is configured with
`"provider": "antigravity"`. It supports two collection paths and defaults to
`"source": "auto"` (trying Google OAuth / `agy` CLI credentials first, then
falling back to a local Antigravity IDE/App language server):

- **Google OAuth / `agy` CLI / Cloud Code API (`"source": "oauth"` or `"agy"`,
  or default in `"auto"`, or when `tokenEnv` / `tokenSecretRef` / `secretRef`
  is set)**: Reads `agy`'s OAuth token from
  `~/.gemini/antigravity-cli/antigravity-oauth-token` (or
  `$ANTIGRAVITY_APP_DATA_DIR`), `~/.gemini/oauth_creds.json`, or the system
  keyring (`service=gemini`, `username=antigravity` via `secret-tool` on Linux
  or macOS Keychain when `"allowKeychain": true` is set), as well as explicit
  `configDir`, `tokenEnv`, `tokenSecretRef`, or `secretRef` overrides.
  Refreshes expired tokens via `oauth2.googleapis.com/token` when a refresh
  token and `client_id` (or `ANTIGRAVITY_OAUTH_CLIENT_ID`) are available,
  queries `v1internal:retrieveUserQuotaSummary`, and also calls
  `v1internal:loadCodeAssist` + `v1internal:retrieveUserQuota`. Non-Gemini
  summary groups (such as `5h · Cl/GPT` and `7d · Cl/GPT`) come from
  `retrieveUserQuotaSummary` (Gemini groups in the summary are ignored), while
  Gemini rows come solely from `retrieveUserQuota` (plus the tier label when
  absent), one row per reported Gemini model labelled with Google's own model
  ID (for example `gemini-3-flash`, `gemini-4-hydrogen-sonar`,
  `gemini-2.5-pro`) and its own remaining percentage and reset time. If
  `retrieveUserQuota` fails, the non-Gemini summary alone is returned; when the
  summary fails or reports no non-Gemini groups, `retrieveUserQuota` is used on
  its own.
- **Local Antigravity IDE/App language server (`"source": "local"` or fallback
  in `"auto"`)**: Finds a running Antigravity IDE or desktop app language
  server process (matching `--app_data_dir` when `configDir` is set), discovers
  its loopback port, and queries Connect-RPC on `127.0.0.1`:
  `RetrieveUserQuotaSummary`, followed by `GetUserStatus` (falling back to
  `GetCommandModelConfigs` if `GetUserStatus` fails or omits model quota
  configs). Non-Gemini summary groups come from `RetrieveUserQuotaSummary`
  (Gemini groups in the summary are ignored), while Gemini rows come solely
  from the per-model response, one row per reported Gemini model using its
  reported model ID (falling back to its label when no model ID is present). If
  both model calls fail, the non-Gemini summary alone is returned; when the
  summary fails or reports no non-Gemini groups, the model response is used on
  its own. TLS verification is relaxed strictly for `127.0.0.1` self-signed
  certificates and CSRF tokens are redacted from errors.

Antigravity cards widen their label column so full Gemini model IDs display
untruncated when the pane width allows, while other providers keep the standard
12-column label width. In panes too narrow to fit a full model ID alongside the
bar, percentage, and reset time, the label truncates with `…` so every line
stays within the pane width.

Ordinary Google AI Studio API keys (`"authType": "api"` or `"source": "api"`)
do not expose a prepaid balance endpoint and are shown as **unknown**, never as
zero.

### Command Code and OpenCode Zen

Command Code uses `COMMAND_CODE_API_KEY` (or `tokenEnv`/`tokenSecretRef`) to
collect the official subscription credit balance and its 5-hour and weekly
windows. When `monthlyCredits` is reported, each subscription window's usable
headroom is capped by the remaining monthly balance so a drained subscription
does not show 100% capacity on an unstarted window; purchased/free extra
credits remain on their own line, and an omitted monthly balance leaves the
windows uncapped rather than fabricating zero. OpenCode Zen accepts the same
credential configuration and verifies it against Zen's authenticated models
endpoint. Zen is pay-as-you-go and currently does not publish a balance or
monthly-spend-limit endpoint for API keys, so it is deliberately shown as
**unknown**, never as zero.

### Ultramarine (Paper Instruments)

Ultramarine uses `PAPERINSTRUMENTS_API_KEY` (or `tokenEnv`/`tokenSecretRef`) to
read `GET https://api.paperinstruments.com/v1/usage`. The prepaid balance comes
from `available_nanodollars`, and any `reserved_nanodollars` held for in-flight
requests is shown in the limit detail. Ultramarine has no monthly spend cap, so
the card shows the remaining balance without a percentage or reset time.

### ChatGPT/OpenAI

Each ChatGPT account needs its own `CODEX_HOME`. The plugin starts the official
`codex app-server --stdio` with that home, performs the initialize/initialized
handshake, and requests `account/read` plus `account/rateLimits/read`. It
correlates JSON-RPC responses by ID and ignores interleaved notifications. Codex
owns authentication, storage, and refresh; the plugin never reads `auth.json`
or copies OAuth tokens.

Ordinary OpenAI API keys do not expose a reliable prepaid balance. Such an
account is displayed as unknown rather than using historical organization cost.

### Claude/Anthropic

The plugin resolves each Claude account's config dir the same way Claude Code
does: an explicit `configDir` wins, then `CLAUDE_CONFIG_DIR` (`~`-expanded),
then the default `~/.claude`. This means the `.claude-accounts/<name>` prefix
workflow — running Claude with `CLAUDE_CONFIG_DIR=~/.claude-accounts/<name>`
— is followed automatically once `allowKeychain` is on; no per-account
`configDir` is required. Setting `configDir` explicitly is still recommended
when the pane process might not inherit `CLAUDE_CONFIG_DIR`.

On macOS, Claude Code namespaces its Keychain item by config dir. The default
`~/.claude` dir uses the un-suffixed `Claude Code-credentials` service; any
other dir uses `Claude Code-credentials-<sha256(abs_config_dir)[:8]>`, so each
`.claude-accounts/<name>` prefix gets its own isolated OAuth item. The plugin
derives that suffix identically and reads the matching item — `CLAUDE_CONFIG_DIR`
*does* isolate subscription logins on macOS. `allowKeychain` must still be
opt-in per account.

A second macOS subscription that is *not* reachable via a distinct config dir
needs a **named** Keychain item selected by a `macos-keychain` `secretRef`.
The plugin asks `security` for the configured
service and account and never writes, logs, or renders the returned value.
What that item holds decides how it is collected:

- If it holds the same OAuth-shaped payload Claude Code writes to the
  standard item (a `claudeAiOauth` object, or that object's fields directly
  — `accessToken`, `expiresAt`, etc.), the plugin authenticates the official
  `api.anthropic.com/api/oauth/usage` endpoint with it and collects live
  quota for that second subscription **independently** of the standard
  account. Create it by copying the second account's own signed-in
  credential out of the standard item into a distinct service/account pair,
  for example:

  ```bash
  # After signing the second subscription into Claude Code so it is the
  # one currently in the standard "Claude Code-credentials" item:
  security add-generic-password -U -s herdr-model-capacity-claude -a personal \
    -w "$(security find-generic-password -s "Claude Code-credentials" -w)"
  #
  # If the second subscription uses its own CLAUDE_CONFIG_DIR prefix, read
  # the namespaced item instead:
  #   service="Claude Code-credentials-$(printf '%s' "$CLAUDE_CONFIG_DIR" | shasum -a 256 | cut -c1-8)"
  #   security add-generic-password -U -s herdr-model-capacity-claude -a personal \
  #     -w "$(security find-generic-password -s "$service" -w)"
  ```

  Re-run this if you ever re-sign that subscription into Claude Code
  from scratch and want the copy reset; the plugin otherwise keeps the
  copy fresh itself (see the Claude access-token refresh note below), so
  you do not need to re-run this command on every token rotation.

- If it holds an official `claude setup-token` credential (or any other
  non-OAuth-shaped secret), that token can still pass Claude authentication
  and inference, but Claude's OAuth usage endpoint does not authorize it.
  The plugin never guesses this from the account/service name — it looks at
  the resolved payload's shape — and shows **quota unsupported for this
  credential type** rather than treating the eventual HTTP 403 as zero.

Two accounts with an identical `secretRef` (same `service` and `account`) are
rejected as a duplicate Keychain reference rather than shown as a third
subscription — do not add a second account entry pointing at a Keychain item
that already duplicates a registered subscription (for example, a stray
`personal` item left over from an earlier setup).

The OAuth usage endpoint is not a documented public API. The plugin reads
the OAuth payload Claude Code stores (`~/.<configDir>/.credentials.json` or
the namespaced `Claude Code-credentials[-<fingerprint>]` Keychain item) and,
**when the access token has expired**, refreshes it itself using the
`refresh_token` grant against Claude Code's own token endpoint
(`https://platform.claude.com/v1/oauth/token`, with Claude Code's static CLI
client id), then persists the refreshed — and any rotated — token back to the
same store. This is why the pane keeps reporting live usage between Claude
Code sessions instead of going stale with `last refresh failed: Claude OAuth
access token expired`. The refresh token itself may rotate on use; persisting
it back is what keeps both Claude Code and the next herdr refresh working.

With `allowKeychain` on, a current file token is used first. Otherwise the
Keychain item is checked too, even if the file is unreadable or malformed, and a
usable credential in either store is enough. The account is signed out only when
neither store has one; an unreadable file, or a malformed file or Keychain item,
is reported as an error instead.

While the access token is still current, an expired refresh token does not mark the
account signed out; once the access token has expired and no usable refresh
token is present (missing, blank, or already expired), or the refresh endpoint
rejects the grant with `invalid_grant`, the plugin removes any cached quota and
renders the account as one dimmed "signed out" line with the recovery command
(for a named Keychain `secretRef`, signing in and updating that named item).
It also records the sign-out time in a marker file beside the cache (each sign-out
adds its own; the newest counts), so a slower collection that started earlier
cannot bring the old quota back. If the marker cannot be written, the card warns
that an older quota may reappear. No refresh waits on another.
Successful values are cached; lookup, network, and server failures retain stale
values for at most 24 hours and label their age. Each account refreshes
independently — editing one account's `configDir`, `allowKeychain`, or
`secretRef` only invalidates that account's cache. `allowKeychain` is always
an explicit opt-in, including when `configDir` is omitted. Ordinary
Anthropic API keys do not expose a credit-balance endpoint.

This named-Keychain path is macOS-only, requires the `security` CLI, and
only recognizes the two payload shapes above; a malformed JSON blob or an
OAuth object missing `accessToken` falls back to the unsupported-credential-
type result rather than an error that looks like an outage. A confirmed missing
named Keychain item or an expired OAuth copy with no usable refresh renders as
signed out with instructions to sign in and update that item; a
non-`macos-keychain` `secretRef` kind or a Keychain lookup failure (such as a
locked Keychain) remains an ordinary configuration/collection error instead.

### OpenRouter

Create an ordinary inference key on OpenRouter's [API Keys
page](https://openrouter.ai/settings/keys), or create a management key on its
[Management API Keys page](https://openrouter.ai/settings/management-keys).
These credentials report different capacity:

- `tokenEnv` or `tokenSecretRef` uses `/api/v1/key` and reports that individual
  key's **spending limit** and reset policy. This is not the account's purchased
  credit balance. A key without a limit is shown as valid and unlimited at key
  scope, rather than as an authentication failure.
- `managementKeyEnv` or `managementSecretRef` uses `/api/v1/key` to verify the
  credential type and safe masked label, then `/api/v1/credits` to report
  **account-wide OpenRouter credits**.

The configured account label is the card heading, so multiple keys remain
distinguishable. The full credential is never shown or cached. A credential
whose actual type does not match its configured field is rejected with a
configuration error.

On macOS, store a management key in Keychain without putting it in Herdr's
launch environment. This command prompts for the key securely (`-w` must remain
the final option):

```bash
security add-generic-password -U \
  -s herdr-model-capacity-openrouter \
  -a management \
  -w
```

Then configure the `managementSecretRef` shown in the registry example above.
For an ordinary key, use a distinct account selector such as `ordinary` and the
field `tokenSecretRef`.

Environment variables remain available for automation:

```json
{
  "tokenEnv": "OPENROUTER_API_KEY"
}
```

or, for account-wide credits:

```json
{
  "managementKeyEnv": "OPENROUTER_MANAGEMENT_KEY"
}
```

Configure exactly one of `tokenEnv`, `managementKeyEnv`, `tokenSecretRef`, or
`managementSecretRef`; combining an environment-variable field with a secret
reference is an error. With one explicit field, that source is authoritative
and ambient variables are ignored. With none, collection falls back first to
`OPENROUTER_API_KEY`, then to the OpenRouter API key in a configured
`piAuthPath`. Secret-reference selectors are included in cache fingerprints,
but resolved keys are not.

### Amp

An Amp account runs the official authenticated `amp usage` command. Amp CLI
owns login and credential storage; the plugin does not read Amp token files or
call Amp's internal billing API. The command runs non-interactively with null
stdin, color disabled, and a 10-second overall timeout.

The parser supports the current version-1 text forms for Amp Free dollar or
daily-percent capacity, separate subscription “other” and “orb” lanes,
individual credits, and multiple workspace balances. Both the plain
(`Subscription <plan>: …`, `Individual credits: …`) and current Markdown-bold
(`**<plan> Subscription:** …`, `**Individual credits:** …`) label forms are
accepted. Dollar balances render as dollars. The subscription line's body is
accepted in both its older plain-percentage form (`X% other usage and Y% orb
usage remaining - resets upon renewal in N days`) and its current form
reporting absolute agent-dollar and orb-hour amounts alongside percentages and
a billing period (`agent usage $A of $B remaining (X%), orb usage Ch of Dh
<name> orb hours remaining (Y%) - period …, ends in N days`); only the two
percentages and the days-until-renewal are kept, the absolute amounts and
period dates are discarded. A subscription renewal timestamp is only
approximated when the CLI reports a number of days; “resets daily” is
retained as detail without inventing an exact timestamp. Identity lines,
trailing CLI advice (including the `# Run amp usage --details` hint), and the
raw output are ignored, and the registry's `accountId` and `label` remain
authoritative.

If `amp usage` output includes lines the parser does not recognize alongside
successfully parsed limits, those limits stay visible and the card shows a
generic, non-sensitive warning that some output was not understood—raw output
is never rendered or persisted. A malformed known capacity line (for example, a
changed `Workspace` or subscription line) is dropped rather than kept with a
possibly wrong value. Only when nothing at all can be parsed, or the CLI
reports a signed-out identity, does the card become unavailable.

Amp CLI currently exposes one authenticated identity to `amp usage`, so only one
Amp billing account may be configured. A missing CLI, signed-out identity,
timeout, command error, or fully unrecognized capacity text makes a
never-fetched card unavailable and retains a previous successful value as
stale—never as zero. Because `amp usage` is a human-readable, versioned text
contract, a future CLI wording change may require a parser update.

## Security model

- The registry stores labels, home/config paths, environment-variable names,
  and Keychain service/account references—never OAuth or setup-token values.
- Codex app-server is the sole owner of Codex auth and refresh.
- Amp CLI is the sole owner of Amp authentication; Amp credentials and raw
  identity output are not stored.
- Provider responses cached under the plugin state directory contain normalized
  limits, safe masked OpenRouter key labels, and errors—not credentials. An
  Amp partial-parse warning is a fixed, generic message and never includes raw
  provider output or identity text.
- Diagnostics do not include secret values.

## Development

`plugin link` does not run manifest build commands, so build first:

```bash
cargo test
bash bin/build.sh
herdr plugin link "$PWD"
```

Focused checks:

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
bash -n bin/*.sh
```

For a manual smoke test with one explicit account card for every provider and
agent bindings hidden, run:

```bash
bash bin/manual-test.sh
```

Use `--probe` for normalized JSON or `--herdr` to back up the current plugin
registry, install the four-provider test registry, and link this checkout. The
script includes each account home under `~/.claude-accounts` and
`~/.codex-accounts`; `~/.claude` and `~/.codex` are used only when their account
directories are absent.

The original implementation brief and research notes are in [SPEC.md](SPEC.md).

## License

[MIT](LICENSE)

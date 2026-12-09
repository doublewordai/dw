# Authentication

## Browser & Device Login (recommended)

```bash
dw login
```

Opens your browser to authenticate via OAuth 2.0 (PKCE). For remote SSH sessions without a local browser, use RFC 8628 device authorization:

```bash
dw login --device
```

Credentials are stored in `~/.dw/credentials.toml` with 0600 permissions, and short-lived access tokens are refreshed automatically. Local coding agents and scripts can fetch a fresh credential via `dw auth token`.

### Logging into an Organization

```bash
dw login --org my-org
```

When you log in with `--org`, the CLI stores OAuth credentials scoped to that organization. Batches, files, webhooks, requests, and usage are scoped and billed to the org.

### Custom Account Name

```bash
dw login --as work
```

By default the account is named after your display name or org. Use `--as` to set a custom name.

## Headless & CI Authentication

For CI pipelines and headless workloads, use OIDC workload federation (`DW_API_KEY` or `--api-key` with an exchanged workload JWT) or create an API key in the web console at [app.doubleword.ai](https://app.doubleword.ai):

```bash
export DW_API_KEY="<oidc-jwt-or-api-key>"
# or persist an API key locally:
dw login --api-key <YOUR_INFERENCE_KEY>
```

Inference-only API keys and OIDC workload tokens can run files, batches, streaming, real-time inference, and `dw models list / get` (via `/v1/models`). Admin endpoints (`dw whoami`, `dw usage`, `dw requests`, and `dw webhooks`) require OAuth authentication (`dw login` / `dw login --device`).

## Credentials Storage

Credentials are stored in `~/.dw/credentials.toml`:

```
~/.dw/
├── config.toml        # Active account, server URLs
└── credentials.toml   # API keys (0600 permissions)
```

## Logging Out

```bash
# Log out of the active account
dw logout

# Log out of a specific account
dw logout work

# Log out of all accounts
dw logout --all
```

## Checking Your Identity

```bash
dw whoami
```

Shows the authenticated user and active organization (if any).

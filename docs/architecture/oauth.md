# OAuth contract

MCP clients that cannot hold a static token (such as Claude on web and mobile) connect through browser OAuth. Approved connections behave identically to token connections in [mcp.md](../features/mcp.md).

`HUB` refers to `TEMUKU_PUBLIC_URL`. If `TEMUKU_PUBLIC_URL` is unset or neither HTTPS nor loopback, all OAuth endpoints return `404`.

## Rules

1. Only the user on the consent page chooses rights and servers. Requested scopes are displayed for review, never preselected, and the form defaults to `read`.
2. Authorization codes work once, expire after 60 seconds, and are bound to one client, one redirect URI, and one PKCE verifier.
3. Redirects only go to an exact string match registered by the client. Until both client and redirect URI are verified, errors render on Temuku's page and never redirect.
4. Refresh tokens are single-use. Replaying a refresh token immediately revokes the connection, logs the event, and sends an alert. Concurrent refresh requests or retries after a dropped response trigger the same revocation; the user simply reconnects.
5. Codes and tokens are stored as hashes and never appear in logs, errors, or HTML.

## Endpoints

| Path | Answer |
|---|---|
| `GET /.well-known/oauth-protected-resource/mcp` and `.../oauth-protected-resource` | `{resource: "HUB/mcp", authorization_servers: ["HUB"], scopes_supported, bearer_methods_supported: ["header"], resource_name: "Temuku"}` |
| `GET /.well-known/oauth-authorization-server` | `issuer: "HUB"`, endpoints below, `response_types_supported: ["code"]`, `grant_types_supported: ["authorization_code", "refresh_token"]`, `code_challenge_methods_supported: ["S256"]`, `token_endpoint_auth_methods_supported: ["none"]`, `authorization_response_iss_parameter_supported: true`, `scopes_supported: ["read", "logs", "deploy", "propose"]` |
| `POST /oauth/register` | Dynamic client registration (`201`) |
| `GET /oauth/authorize` | Web app consent page |
| `POST /oauth/token` | Exchanges an authorization code or refresh token |
| `POST /oauth/revoke` | Revokes the connection, logs it, and sends a notification. Always returns `200`, even for unknown tokens |

Unauthenticated `/mcp` requests return `401` with:

```
WWW-Authenticate: Bearer resource_metadata="HUB/.well-known/oauth-protected-resource/mcp", scope="read"
```

### Stateless registration

Registration stores nothing in the database. The `client_id` is `tmc_` plus base64url-encoded `{name, redirect_uris}`, revalidated on every request.

- **Client name**: sanitized using connection naming rules ([mcp.md](../features/mcp.md)), capped at 100 characters, with invalid characters replaced by spaces. Returned as `client_name`.
- **Redirect URIs**: 1 to 5 URIs, max 500 characters each, `https` or loopback `http` (`localhost`, `127.0.0.1`, `[::1]`), no fragments or userinfo, lowercase ASCII hosts, dotted-quad IPv4. Invalid values return `invalid_redirect_uri` or `invalid_client_metadata`.
- **Auth method**: public clients only (`token_endpoint_auth_method` is always returned as `none`). URL-based client IDs (CIMD) are not supported yet.

### Tokens and codes

- Access tokens (`tma_`) last 1 hour and only work on `/mcp`.
- Refresh tokens (`tmf_`) last 30 days of inactivity (capped by the connection's expiry) and only work on `/oauth/token`. Refreshing replaces both tokens and invalidates the previous access token immediately. Static `tmm_` tokens cannot be used at `/oauth/token`.
- When sent, `resource` must equal `HUB/mcp` at both consent and token endpoints.
- Authorization codes live in memory (max 5 per user) and are cleared on hub restart or password change. Any request referencing a code consumes it immediately, even if validation fails. Rights are re-checked against the user's current permissions at exchange time.
- Token errors follow RFC 6749 with `Cache-Control: no-store`. Unknown code/token attempts are rate-limited to 30/minute per IP (`429` with `Retry-After`) and never write to the database.
- Cross-origin browser requests are rejected (`OPTIONS` returns `405` with no CORS headers).

## Consent

After login (including TOTP), the web app loads `/oauth/authorize` and forwards the raw query string (without `?`) to the hub. Duplicate query parameters fail with `invalid_request` on the page itself; unknown fields and scopes are ignored.

| Method and path | Body | Result |
|---|---|---|
| `POST /api/oauth/check` | `{query: string}` | `Consent`, or `400` with an error message |
| `POST /api/oauth/approve` | `{query, name, rights, servers: string[] \| null, days}` | `{redirect: string}` with `code`, `state`, `iss`. Same errors as `POST /api/connections` |
| `POST /api/oauth/deny` | `{query}` | `{redirect: string}` with `error=access_denied`, `state`, `iss` |

```ts
type Consent = { client: string; address: string; asks: Right[]; loopback: boolean }
  // client: untrusted client name; address: redirect host
```

The connection is created only when the code is exchanged, so abandoned codes leave no rows. OAuth connections set `kind: 'oauth'` and `client` to `"Name (host)"` (for example, `Claude (claude.ai)`).

## Web UI

The consent page renders without a sidebar. It displays the untrusted client name (with a warning that anyone can pick it), redirect host, signed-in user, connection name, rights, servers, expiry, and Deny/Allow buttons (Allow is not auto-focused).

A warning reminds the user to continue only if they started the flow themselves, and highlights any redirect outside `claude.ai`, `claude.com`, or loopback. The **AI agents** page explains how to add `HUB/mcp` as a connector in `claude.ai`.

# nebula-plugin-http

The first-party **`http`** plugin: any HTTP API as a resource, and the action
that sends a request to it. With it a workflow calls a service that has no plugin
of its own.

| Key | Kind | What it is |
|-----|------|------------|
| `http.api` | resource | One HTTP API: base URL, bounds of a request, at most one credential |
| `http.request` | action | One request to an `http.api` resource and its answer |

The credential types come from the plugins `core`, `github`, `google`,
`microsoft` and `slack`, which this one depends on.

## `http.api`

Every run that uses the row shares its connection pool and its rate limit.

| Setting | Default | |
|---|---|---|
| `base_url` | required | Origin and optional prefix. `https`, or `http` for a loopback host |
| `api_key_header` | `X-API-Key` | Header a bound API key is sent in |
| `request_timeout_ms` | `30000` | One request, its answer included |
| `connect_timeout_ms` | `5000` | One connection, TLS included |
| `max_response_bytes` | `1048576` | A larger answer fails the request |
| `user_agent` | `nebula` | |
| `extra_root_certificates_pem` | none | For a private certificate authority. Verification cannot be turned off |

Bind at most one credential, or none for a public API:

| Slot | Credential type | What is sent |
|---|---|---|
| `bearer_token` | `bearer_token` | `Authorization: Bearer …` |
| `api_key` | `api_key` | the key in `api_key_header` |
| `basic_auth` | `basic_auth` | `Authorization: Basic …` |
| `oauth2` | `oauth2` | `Authorization: Bearer …` with the current access token |
| `github`, `google`, `microsoft`, `slack` | `github.oauth2` and so on | the same, for the account of that service |

The credential is added to each request. A refreshed one applies to the next
request without a new connection, and a resource whose credential was revoked
sends nothing.

## `http.request`

Input: `method`, `path`, `query`, `headers`, `body` (`none`, `json`, `form`,
`text`), `idempotency_key`, `accept_rejections`, `max_attempts`.

Output:

```json
{
  "status": 200,
  "headers": {"content-type": "application/json"},
  "body": {"id": 42},
  "body_format": "json"
}
```

`body_format` is `json`, `text`, `base64` (the body is not UTF-8) or `empty`.
`Set-Cookie` is left out of `headers`.

What an answer means:

| Answer | Result |
|---|---|
| `2xx`, `3xx` | The node succeeds. Redirects are not followed |
| `401` | The credential is renewed and the node may be repeated, see below. The node succeeds with `accept_rejections` |
| Any other `4xx` that a repeat would not change | The node fails, or succeeds with `accept_rejections` |
| `408`, `425`, `429`, `5xx`, no answer | The request is repeated where that is safe, then the node fails |

When an API stops answering (no connection, a lost one, `502`, `503`, `504`),
its resource does not go on asking for every node. After five such calls in a
row the nodes wait, at most ten seconds, while one request at a time tries the
API again; past that a node fails with "the service does not answer", and one
with a retry policy runs again. The resource shows as `failed` with the reason
`temporary` until the API answers.

The record of a failed node says which it was, such as `404 Not Found` or
`could not connect`. It never quotes the answer; for that, set
`accept_rejections`.

A `401` says that the provider no longer takes the token. If the credential can
be renewed, such as one of OAuth2 with a refresh token, Nebula renews it at once
instead of at its expiry, and a node with a retry policy runs again after 40
seconds, a `POST` too, because a refused request did nothing. A key that nobody
can renew fails the node. With `accept_rejections` the `401` is an answer like
any other and nothing is renewed.

A request that may have reached the provider is repeated only if that is safe:
`GET`, `HEAD`, `OPTIONS`, `PUT` and `DELETE`, or a `POST` or `PATCH` with an
`idempotency_key`. The provider then gets an `Idempotency-Key` header made from
the text, the same in every run, so use a text that names the thing (`order-42`).

## Security

- The credential goes to the base URL's origin only: a path cannot leave it or
  its prefix, and redirects are not followed.
- Whoever may bind a credential to a row also chooses its base URL, and so where
  the secret is sent. That is also true for the account of a named service. Give
  the right to edit resources with that in mind.
- A request cannot set `Authorization`, `Proxy-Authorization` or `Cookie`, nor a
  header that frames the message (`Host`, `Content-Length`, …).
- A row connects to public addresses only, checked on the address itself, so a
  public name for a private address does not help. Otherwise everyone who may
  create a resource could reach the network the worker runs in, cloud metadata
  endpoints included. `NEBULA_HTTP_PRIVATE_NETWORK=allow` on the server and on
  `nebula-worker` lifts that.
- URLs, header values and bodies are never logged. An error says what happened,
  not what was sent.

## Limits

Requests are buffered. There are no cookies, client certificates, proxies, file
uploads, query-string API keys or `http` to a remote host.

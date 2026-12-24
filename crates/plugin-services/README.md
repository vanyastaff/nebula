# nebula-plugin-services

The first-party plugins **`github`**, **`google`**, **`microsoft`** and
**`slack`**. Each contributes the credential type of one service: the user enters
the application they registered there, and a slot that asks for a GitHub account
takes nothing else.

| Type | Account | Form |
|------|---------|------|
| `github.oauth2` | A GitHub.com account, through an OAuth app or a GitHub App | Client ID, client secret, scopes (empty for a GitHub App) |
| `google.oauth2` | A Google account, through a client of your Google Cloud project | Client ID, client secret, scopes |
| `microsoft.oauth2` | A work, school or personal account, through an application in Microsoft Entra ID | Client ID, client secret, tenant (`common` when empty), scopes |
| `slack.oauth2` | The bot of a Slack app in one workspace | Client ID, client secret, bot scopes |

A service that is not here takes the `oauth2` type of the `core` plugin, whose
form asks for the addresses.

## The callback address

The service sends the browser back to one address of the deployment, set with
`NEBULA_CRED_CALLBACK_URL` on the server. Register the same address with the
application at the service, character by character. It belongs to a page of the
client application, which hands what it received to `resolve/continue`. Without
the setting a login fails with `oauth.callback_url_not_configured`.

## What each service needs

These follow the documentation of each service. No test in this repository talks
to a live one.

| Service | What the type takes care of |
|---|---|
| GitHub | Asks `GET /user` whose token it is, which no scope is needed for |
| Google | Adds the scopes `openid` and `email`, so that the login names the account. Asks for offline access and for consent every time; otherwise a user who agreed before gets no refresh token |
| Microsoft | Adds the scopes `offline_access`, without which there is no refresh token, and `openid` and `profile`, so that the login names the account. The other scopes must belong to one API |
| Slack | Joins scopes with commas. Sends no PKCE: an app has to turn it on, cannot turn it off again, and its refresh tokens then end after 30 days. Asks `auth.test` which workspace the token belongs to, which no scope is needed for |

A token of a GitHub OAuth app or of a Slack app without token rotation may not
expire. There is nothing to renew then.

## Limits

- GitHub Enterprise Server and the national clouds of Microsoft have other
  addresses: use the `oauth2` type.
- Slack can issue a token for the user who installs the app as well.
  `slack.oauth2` asks only for the one of the bot.
- `github.oauth2` and `slack.oauth2` can be checked: the check says whether the
  service still takes the token. `google.oauth2` and `microsoft.oauth2` cannot.
- No type checks permissions: a missing one shows when an action uses the
  account.

## Adding a service

Read the authorization and refresh pages of the service first; almost each has
one deviation. A service is one file with a `#[credential]` type and an
`OAuth2Service`, a constructor in `ServicePlugin`, and a case in `src/tests.rs`
that compares the login request and the token request with the documentation. A
service that sends no ID token gets a `test` with an `OAuth2Whoami`, and a case in
`apps/server/src/credential_account_tests.rs`. The key is `<plugin>.oauth2`. It is stored with every credential and never changes.

A plugin outside this repository does the same with
`nebula_sdk::integration::credential`, whose documentation has an example.

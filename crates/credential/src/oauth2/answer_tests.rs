use nebula_storage_port::SecretBytes;

use super::*;

fn response(status: u16, body: &[u8]) -> OAuthResponse {
    OAuthResponse::try_new(status, SecretBytes::new(body.to_vec()))
        .expect("test response is policy-valid")
}

fn read(status: u16, body: &str) -> TokenAnswer {
    read_token_answer(&response(status, body.as_bytes()), Utc::now())
}

fn issued(body: &str) -> IssuedTokens {
    match read(200, body) {
        TokenAnswer::Issued(tokens) => tokens,
        other => panic!("{body} must be read as tokens, got {other:?}"),
    }
}

fn refusal(status: u16, body: &str) -> Refusal {
    match read(status, body) {
        TokenAnswer::Refused(refusal) => refusal,
        other => panic!("{status} {body} must be read as a refusal, got {other:?}"),
    }
}

#[track_caller]
fn assert_unclear(status: u16, body: &str) {
    match read(status, body) {
        TokenAnswer::Unclear(answer) => assert_eq!(answer.status, status),
        other => panic!("{status} {body} proves nothing, got {other:?}"),
    }
}

#[test]
fn every_field_of_a_success_is_read() {
    let now = Utc::now();
    let TokenAnswer::Issued(tokens) = read_token_answer(
        &response(
            200,
            br#"{
                "access_token":"new-token",
                "token_type":"bEaReR",
                "refresh_token":"refresh-2",
                "expires_in":3600,
                "scope":"read write"
            }"#,
        ),
        now,
    ) else {
        panic!("a complete success must be read as tokens");
    };
    assert_eq!(tokens.access_token.expose_secret(), "new-token");
    assert_eq!(
        tokens
            .refresh_token
            .expect("the answer has a refresh token")
            .expose_secret(),
        "refresh-2"
    );
    assert_eq!(
        tokens.expires_at,
        Some(now + chrono::Duration::seconds(3600))
    );
    assert_eq!(
        tokens.scopes,
        Some(vec!["read".to_owned(), "write".to_owned()])
    );
}

/// Shapes taken from the documentation of each provider.
#[test]
fn real_providers_answer_in_their_own_way() {
    // GitHub, an OAuth app: scopes joined with a comma, no lifetime.
    let github =
        issued(r#"{"access_token":"gho_16C7e42F","scope":"repo,gist","token_type":"bearer"}"#);
    assert_eq!(
        github.scopes,
        Some(vec!["repo".to_owned(), "gist".to_owned()])
    );
    assert_eq!(github.expires_at, None);

    // GitHub, a GitHub App: the scope is always an empty string.
    let github_app = issued(
        r#"{"access_token":"ghu_1","expires_in":28800,"refresh_token":"ghr_1",
            "refresh_token_expires_in":15897600,"scope":"","token_type":"bearer"}"#,
    );
    assert_eq!(github_app.scopes, Some(Vec::new()));

    // Slack: a bearer token named after who holds it, and an `ok` flag.
    let slack = issued(
        r#"{"ok":true,"access_token":"xoxb-1","token_type":"bot",
            "scope":"commands,incoming-webhook","bot_user_id":"U0KRQLJ9H",
            "authed_user":{"id":"U1234","scope":"chat:write",
                           "access_token":"xoxp-1234","token_type":"user"}}"#,
    );
    assert_eq!(slack.access_token.expose_secret(), "xoxb-1");
    assert_eq!(
        slack.scopes,
        Some(vec!["commands".to_owned(), "incoming-webhook".to_owned()])
    );

    // Atlassian: no token type.
    let atlassian = issued(
        r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"scope":"read:jira-work"}"#,
    );
    assert_eq!(atlassian.access_token.expose_secret(), "at");

    // Twitch: the scopes are a list.
    let twitch = issued(
        r#"{"access_token":"at","expires_in":14124,"refresh_token":"rt",
            "scope":["channel:moderate","chat:edit"],"token_type":"bearer"}"#,
    );
    assert_eq!(
        twitch.scopes,
        Some(vec!["channel:moderate".to_owned(), "chat:edit".to_owned()])
    );

    // A lifetime as text, which Go's `golang.org/x/oauth2` accepts for the same
    // reason.
    let now = Utc::now();
    let TokenAnswer::Issued(text) = read_token_answer(
        &response(200, br#"{"access_token":"at","expires_in":"3600"}"#),
        now,
    ) else {
        panic!("a lifetime as text is a lifetime");
    };
    assert_eq!(text.expires_at, Some(now + chrono::Duration::seconds(3600)));
}

#[test]
fn granted_scopes_are_listed_once_whatever_separates_them() {
    for (scope, expected) in [
        (r#""read  write""#, vec!["read", "write"]),
        (r#""read, write""#, vec!["read", "write"]),
        (r#""read read""#, vec!["read"]),
        (r#"["read write","read"]"#, vec!["read", "write"]),
        (r#""!~""#, vec!["!~"]),
    ] {
        let tokens = issued(&format!(r#"{{"access_token":"at","scope":{scope}}}"#));
        assert_eq!(tokens.scopes.expect("the scopes are reported"), expected);
    }
    assert_eq!(issued(r#"{"access_token":"at"}"#).scopes, None);
}

#[test]
fn a_success_with_one_unusable_field_issues_nothing() {
    for body in [
        r#"{"token_type":"Bearer"}"#,
        r#"{"access_token":"new-token","token_type":"secret-canary"}"#,
        r#"{"access_token":"new-token","token_type":"DPoP"}"#,
        r#"{"access_token":"","token_type":"Bearer"}"#,
        r#"{"access_token":"has space","token_type":"Bearer"}"#,
        r#"{"access_token":"has\u0000control","token_type":"Bearer"}"#,
        r#"{"access_token":"t\u00f6k\u00e9n","token_type":"Bearer"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","refresh_token":""}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","refresh_token":"has space"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","refresh_token":"t\u00f6k\u00e9n"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","scope":"read\twrite"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","scope":"read\u0022write"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","scope":"read\u005cwrite"}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","scope":7}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","expires_in":18446744073709551615}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","expires_in":9223372036854775807}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","expires_in":-1}"#,
        r#"{"access_token":"new-token","token_type":"Bearer","expires_in":"soon"}"#,
        r#"{"access_token":{"diagnostic-canary":"secret"}}"#,
        "access_token=new-token&token_type=bearer",
        "",
    ] {
        assert_unclear(200, body);
    }
    let too_many_scopes = format!(
        r#"{{"access_token":"new-token","scope":"{}"}}"#,
        "s ".repeat(MAX_GRANTED_SCOPE_BYTES / 2 + 1)
    );
    assert_unclear(200, &too_many_scopes);
}

/// The codes of RFC 6749 and the ones GitHub and Slack use in their place.
#[test]
fn a_known_error_code_is_a_refusal() {
    for (code, expected) in [
        ("access_denied", Refusal::AccessDenied),
        ("invalid_client", Refusal::InvalidClient),
        ("incorrect_client_credentials", Refusal::InvalidClient),
        ("invalid_client_id", Refusal::InvalidClient),
        ("bad_client_secret", Refusal::InvalidClient),
        ("invalid_grant", Refusal::InvalidGrant),
        ("bad_verification_code", Refusal::InvalidGrant),
        ("bad_refresh_token", Refusal::InvalidGrant),
        ("invalid_code", Refusal::InvalidGrant),
        ("code_expired", Refusal::InvalidGrant),
        ("invalid_refresh_token", Refusal::InvalidGrant),
        ("invalid_request", Refusal::InvalidRequest),
        ("invalid_scope", Refusal::InvalidScope),
        ("redirect_uri_mismatch", Refusal::RedirectUriMismatch),
        ("bad_redirect_uri", Refusal::RedirectUriMismatch),
        ("unauthorized_client", Refusal::UnauthorizedClient),
        ("unsupported_grant_type", Refusal::UnsupportedGrantType),
    ] {
        let body = format!(
            r#"{{"ok":false,"error":"{code}","error_description":"canary","error_uri":"https://x"}}"#
        );
        // GitHub and Slack refuse with 200, Atlassian refuses a grant with 403.
        for status in [200, 400, 401, 403] {
            assert_eq!(refusal(status, &body), expected, "{status} {code}");
        }
    }
}

/// A 4xx says that the request was not fulfilled. What is not known is only
/// whether the same request can work later.
#[test]
fn a_client_error_is_a_refusal_whatever_its_body() {
    use Refusal::{NoReason, TemporarilyUnavailable, UnknownReason};
    for (status, body, expected) in [
        (408, "", TemporarilyUnavailable),
        (425, "", TemporarilyUnavailable),
        (429, "too many requests", TemporarilyUnavailable),
        (429, r#"{"error":"invalid_grant"}"#, TemporarilyUnavailable),
        (
            400,
            r#"{"error":"temporarily_unavailable"}"#,
            TemporarilyUnavailable,
        ),
        (400, r#"{"error":"server_error"}"#, TemporarilyUnavailable),
        // Twitch, for a refresh token that is no longer valid.
        (
            400,
            r#"{"error":"Bad Request","status":400,"message":"Invalid refresh token"}"#,
            UnknownReason,
        ),
        (400, r#"{"error":"extension-secret-canary"}"#, UnknownReason),
        (
            400,
            r#"{"error":"invalid_client\u001b[31msecret-canary"}"#,
            UnknownReason,
        ),
        (400, r#"{"error":""}"#, UnknownReason),
        (400, r#"{"message":"no code at all"}"#, NoReason),
        (400, r#"{"error":{"code":"nested"}}"#, NoReason),
        (403, "<html>a gateway</html>", NoReason),
        (404, "", NoReason),
        (404, r#"{"error":"invalid_grant"}"#, Refusal::InvalidGrant),
    ] {
        assert_eq!(refusal(status, body), expected, "{status} {body}");
    }
}

/// None of these proves that the provider issued nothing, so none of them may
/// lead to a second request.
#[test]
fn an_answer_that_is_not_a_clear_refusal_proves_nothing() {
    for (status, body) in [
        (200, r#"{"error":"extension_code"}"#),
        (200, r#"{"error":"server_error"}"#),
        (200, r#"{"access_token":"at","error":"invalid_grant"}"#),
        (400, r#"{"access_token":"at","token_type":"Bearer"}"#),
        (429, r#"{"access_token":"at","error":"invalid_grant"}"#),
        (500, r#"{"error":"invalid_grant"}"#),
        (503, r#"{"error":"invalid_client"}"#),
    ] {
        assert_unclear(status, body);
    }
    for status in [301, 302, 303, 307, 308] {
        assert_unclear(status, "");
        assert_unclear(status, r#"{"error":"invalid_client"}"#);
    }
}

/// An answer with an ID token whose claims are `claims`.
fn account(claims: &str) -> Option<String> {
    let claims = URL_SAFE_NO_PAD.encode(claims);
    let body = format!(r#"{{"access_token":"tok","id_token":"e30.{claims}.sig"}}"#);
    issued(&body).account.map(String::from)
}

#[test]
fn an_id_token_names_the_account() {
    for (claims, expected) in [
        // Google.
        (
            r#"{"iss":"https://accounts.google.com","sub":"1","email":"ann@acme.example"}"#,
            "ann@acme.example",
        ),
        // Microsoft; the claim is the one it keeps for display.
        (
            r#"{"preferred_username":"ann@contoso.example","email":"a@b.example","name":"Ann"}"#,
            "ann@contoso.example",
        ),
        (r#"{"preferred_username":"","name":"Анна"}"#, "Анна"),
        (
            r#"{"preferred_username":7,"email":"a@b.example"}"#,
            "a@b.example",
        ),
    ] {
        assert_eq!(account(claims).as_deref(), Some(expected), "{claims}");
    }
}

#[test]
fn an_id_token_without_a_name_does_not_fail_the_login() {
    for claims in [
        "{}",
        r#"{"sub":"1"}"#,
        "[]",
        "no json",
        r#"{"name":"\u0007"}"#,
    ] {
        assert_eq!(account(claims), None, "{claims}");
    }
    for id_token in [
        r#""""#,
        r#""one part""#,
        r#""a.%%%.c""#,
        "null",
        "7",
        "[1]",
        r#"{"a":1}"#,
    ] {
        let body = format!(r#"{{"access_token":"tok","id_token":{id_token}}}"#);
        assert!(issued(&body).account.is_none(), "{id_token}");
    }
    assert!(issued(r#"{"access_token":"tok"}"#).account.is_none());
}

#[test]
fn nothing_of_an_answer_shows_in_diagnostics() {
    let tokens = read(
        200,
        r#"{"access_token":"access-canary","refresh_token":"refresh-canary","scope":"scope-canary"}"#,
    );
    assert_eq!(format!("{tokens:?}"), "Issued(IssuedTokens(<redacted>))");

    for body in [
        r#"{"error":"code-canary","error_description":"text-canary"}"#,
        r#"{"access_token":"at","token_type":"type-canary"}"#,
        "body-canary",
    ] {
        for status in [200, 400] {
            assert!(!format!("{:?}", read(status, body)).contains("canary"));
        }
    }
    assert_eq!(
        format!(
            "{:?}",
            read(
                400,
                r#"{"error":"invalid_grant","error_description":"canary"}"#
            )
        ),
        "Refused(InvalidGrant)"
    );
}

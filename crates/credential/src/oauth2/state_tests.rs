use super::*;

const TOKEN_URL: &str = "https://provider.example/token?routing=state-url-canary";

fn tokens(refresh_token: Option<&str>, scopes: Option<&[&str]>) -> IssuedTokens {
    IssuedTokens {
        access_token: SecretString::new("tok_abc"),
        refresh_token: refresh_token.map(SecretString::new),
        expires_at: None,
        scopes: scopes.map(owned),
        account: None,
    }
}

fn owned(scopes: &[&str]) -> Vec<String> {
    scopes.iter().map(|&scope| scope.to_owned()).collect()
}

fn login(requested: &[&str], tokens: IssuedTokens) -> OAuth2State {
    let secret = SecretString::new("csecret");
    OAuth2State::from_login(client(&secret), TOKEN_URL, &owned(requested), tokens)
}

fn machine(requested: &[&str], tokens: IssuedTokens) -> OAuth2State {
    let secret = SecretString::new("csecret");
    OAuth2State::from_client_credentials(client(&secret), TOKEN_URL, &owned(requested), tokens)
}

fn client(secret: &SecretString) -> Client<'_> {
    Client {
        id: "cid",
        secret,
        auth_style: AuthStyle::Header,
    }
}

fn pending() -> OAuth2Pending {
    OAuth2Pending {
        token_url: "https://a.com/token?diagnostic=token-url-canary".to_owned(),
        scopes: owned(&["read"]),
        client_id: "cid".to_owned(),
        client_secret: SecretString::new("super_secret"),
        auth_style: AuthStyle::Header,
        pkce_verifier: Some(SecretString::new("verifier-canary")),
        state: "state-canary".to_owned(),
        redirect_uri: "https://app.example.com/oauth2/callback-canary".to_owned(),
    }
}

#[test]
fn a_login_is_renewed_with_its_refresh_token() {
    let mut state = login(&["read"], tokens(Some("ref_1"), None));
    assert!(
        matches!(state.renewal(), Some(Renewal::RefreshToken(token)) if token.expose_secret() == "ref_1")
    );

    state.renew(tokens(None, None));
    assert!(
        matches!(state.renewal(), Some(Renewal::RefreshToken(token)) if token.expose_secret() == "ref_1"),
        "a provider that sends no new refresh token keeps the old one valid"
    );

    state.renew(tokens(Some("ref_2"), None));
    assert!(
        matches!(state.renewal(), Some(Renewal::RefreshToken(token)) if token.expose_secret() == "ref_2")
    );

    assert!(login(&["read"], tokens(None, None)).renewal().is_none());
}

#[test]
fn client_credentials_are_renewed_by_the_same_grant() {
    // Some providers send a refresh token with this grant all the same.
    let mut state = machine(&["read"], tokens(Some("provider-extension"), None));
    assert!(matches!(state.renewal(), Some(Renewal::ClientCredentials)));
    state.renew(tokens(Some("provider-extension"), None));
    assert!(matches!(state.renewal(), Some(Renewal::ClientCredentials)));
}

/// Rows of both kinds were stored before this module existed.
#[test]
fn the_stored_marker_of_client_credentials_does_not_change() {
    let state = machine(&[], tokens(None, None));
    assert_eq!(
        state
            .refresh_token
            .as_ref()
            .expect("the marker is stored")
            .expose_secret(),
        "\0nebula.oauth2.client_credentials.v1"
    );
    assert_eq!((OAuth2State::KIND, OAuth2State::VERSION), ("oauth2", 1));
    assert_eq!(OAuth2Pending::KIND, "oauth2_pending");
}

#[test]
fn a_new_token_does_not_inherit_the_old_deadline() {
    let mut state = login(&[], tokens(Some("ref"), None));
    state.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
    state.renew(tokens(None, None));
    assert_eq!(state.expires_at, None);
}

#[test]
fn a_login_reports_the_scopes_the_provider_granted() {
    assert_eq!(
        login(&["read", "write"], tokens(None, None)).scopes,
        ["read", "write"],
        "no report means as requested"
    );
    // Google answers `email` with a URL, and a user may untick some scopes.
    let google = "https://www.googleapis.com/auth/userinfo.email";
    let mut state = login(
        &["email", "calendar"],
        tokens(Some("ref"), Some(&["openid", google])),
    );
    assert_eq!(state.scopes, ["openid", google]);
    state.renew(tokens(None, None));
    assert_eq!(state.scopes, ["openid", google]);
    // A GitHub App has no scopes and says so.
    assert!(login(&["repo"], tokens(None, Some(&[]))).scopes.is_empty());
}

#[test]
fn a_repeated_grant_only_keeps_scopes_it_can_ask_for_again() {
    for (requested, granted, kept) in [
        (&["read", "write"][..], &["read"][..], &["read"][..]),
        (&["api/.default"], &["Mail.Read"], &["api/.default"]),
        (&["read"], &[], &["read"]),
        (&[], &["default.read"], &[]),
    ] {
        let state = machine(requested, tokens(None, Some(granted)));
        assert_eq!(
            state.scopes, kept,
            "{requested:?} answered with {granted:?}"
        );
    }
}

#[test]
fn state_debug_redacts_secrets() {
    let mut state = login(&["read"], tokens(Some("ref_xyz"), None));
    let debug = format!("{state:?}");
    for secret in ["tok_abc", "ref_xyz", "csecret", "cid", "canary", "example"] {
        assert!(!debug.contains(secret), "{secret} leaked in Debug");
    }
    assert!(debug.contains("[REDACTED]"));
    assert!(debug.contains("Bearer"));

    state.zeroize();
    assert!(state.token_url.is_empty());
}

#[test]
fn state_shows_its_secrets_to_the_encrypted_store_only() {
    let state = login(&["read"], tokens(Some("ref_xyz"), None));
    let redacted = serde_json::to_string(&state).expect("the state serializes");
    for secret in ["tok_abc", "ref_xyz", "csecret"] {
        assert!(
            !redacted.contains(secret),
            "{secret} leaked to a default sink"
        );
    }

    let stored = crate::serde_secret::expose_for_serialization(|| serde_json::to_string(&state))
        .expect("the state serializes for the store");
    let restored: OAuth2State = serde_json::from_str(&stored).expect("the state reads back");
    assert_eq!(restored.access_token.expose_secret(), "tok_abc");
    assert_eq!(restored.client_id.expose_secret(), "cid");
    assert_eq!(restored.client_secret.expose_secret(), "csecret");
    assert!(
        matches!(restored.renewal(), Some(Renewal::RefreshToken(token)) if token.expose_secret() == "ref_xyz")
    );
}

#[test]
fn a_pending_login_scrubs_every_field() {
    let mut pending = pending();
    pending.zeroize();
    assert!(pending.token_url.is_empty());
    assert!(pending.scopes.is_empty());
    assert!(pending.client_id.is_empty());
    assert!(pending.state.is_empty());
    assert!(pending.redirect_uri.is_empty());
    assert!(pending.pkce_verifier.is_none());
    let secret = pending.client_secret.expose_secret();
    assert!(secret.bytes().all(|byte| byte == 0));
}

#[test]
fn a_pending_login_shows_nothing_and_lives_ten_minutes() {
    let pending = pending();
    assert_eq!(format!("{pending:?}"), "OAuth2Pending(<redacted>)");
    assert_eq!(pending.expires_in(), Duration::from_mins(10));
}

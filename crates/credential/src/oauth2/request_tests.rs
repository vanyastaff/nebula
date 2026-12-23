use std::borrow::Cow;

use super::*;

const TOKEN_URL: &str = "https://provider.example/token";

fn scopes(names: &[&str]) -> Vec<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

fn form(request: &TokenPostRequest) -> Vec<(&str, &str)> {
    request
        .form()
        .iter()
        .map(|(name, value)| (name.as_str(), value.expose_secret()))
        .collect()
}

fn authorization<'a>(auth_url: &'a str, scopes: &'a [String]) -> Authorization<'a> {
    Authorization {
        auth_url,
        client_id: "client",
        redirect_uri: "https://app.example/callback",
        scopes,
        scope_separator: ScopeSeparator::Space,
        state: "state",
        code_challenge: Some("challenge"),
    }
}

#[test]
fn each_grant_sends_its_own_fields() {
    let secret = SecretString::new("secret");
    let client = Client {
        id: "client",
        secret: &secret,
        auth_style: AuthStyle::PostBody,
    };
    let verifier = SecretString::new("verifier");
    let code = token_request(
        TOKEN_URL,
        client,
        Grant::AuthorizationCode {
            code: "code",
            redirect_uri: "https://app.example/callback",
            pkce_verifier: Some(&verifier),
        },
    )
    .expect("a valid exchange");
    assert_eq!(
        form(&code),
        [
            ("grant_type", "authorization_code"),
            ("code", "code"),
            ("redirect_uri", "https://app.example/callback"),
            ("code_verifier", "verifier"),
            ("client_id", "client"),
            ("client_secret", "secret"),
        ]
    );
    assert!(code.basic_auth().is_none());

    let requested = scopes(&["read", "write"]);
    let machine = token_request(
        TOKEN_URL,
        client,
        Grant::ClientCredentials { scopes: &requested },
    )
    .expect("a valid grant");
    assert_eq!(
        form(&machine)[..2],
        [
            ("grant_type", "client_credentials"),
            ("scope", "read write")
        ]
    );
    let bare = token_request(TOKEN_URL, client, Grant::ClientCredentials { scopes: &[] })
        .expect("a grant without scopes");
    assert!(form(&bare).iter().all(|(name, _)| *name != "scope"));

    let token = SecretString::new("refresh-1");
    let renewal =
        token_request(TOKEN_URL, client, Grant::RefreshToken(&token)).expect("a valid renewal");
    assert_eq!(
        form(&renewal)[..2],
        [
            ("grant_type", "refresh_token"),
            ("refresh_token", "refresh-1")
        ]
    );
    assert!(
        form(&renewal).iter().all(|(name, _)| *name != "scope"),
        "a renewal keeps the granted scopes by naming none"
    );
}

#[test]
fn header_auth_form_encodes_each_raw_component_before_basic_join() {
    for (raw, expected) in [
        ("client:name", "client%3Aname"),
        ("client%name", "client%25name"),
        ("client+name", "client%2Bname"),
        ("client name", "client+name"),
        ("cliënt", "cli%C3%ABnt"),
    ] {
        let secret = SecretString::new(raw);
        let request = token_request(
            TOKEN_URL,
            Client {
                id: raw,
                secret: &secret,
                auth_style: AuthStyle::Header,
            },
            Grant::ClientCredentials { scopes: &[] },
        )
        .expect("the client is valid");
        let (id, secret) = request.basic_auth().expect("Header auth is Basic");
        assert_eq!(id.expose_secret(), expected);
        assert_eq!(secret.expose_secret(), expected);
        assert_eq!(form(&request), [("grant_type", "client_credentials")]);
    }
}

#[test]
fn a_request_that_cannot_be_sent_is_refused_with_its_reason() {
    let secret = SecretString::new("secret");
    let client = Client {
        id: "client",
        secret: &secret,
        auth_style: AuthStyle::Header,
    };
    let empty = SecretString::new("");
    let long_id = "c".repeat(MAX_CLIENT_ID_BYTES + 1);
    let long_secret = SecretString::new("s".repeat(MAX_CLIENT_SECRET_BYTES + 1));
    for broken in [
        Client { id: "", ..client },
        Client {
            id: &long_id,
            ..client
        },
        Client {
            secret: &empty,
            ..client
        },
        Client {
            secret: &long_secret,
            ..client
        },
    ] {
        assert_eq!(
            token_request(TOKEN_URL, broken, Grant::ClientCredentials { scopes: &[] }).err(),
            Some(InvalidRequest::Client)
        );
    }

    for token in ["", "has space", "\0marker", "tökén"] {
        let token = SecretString::new(token);
        assert_eq!(
            token_request(TOKEN_URL, client, Grant::RefreshToken(&token)).err(),
            Some(InvalidRequest::RefreshToken)
        );
    }

    let too_many: Vec<String> = (0..=MAX_SCOPE_COUNT).map(|n| format!("s{n}")).collect();
    let too_long = vec!["s".repeat(MAX_SCOPE_BYTES + 1)];
    let too_much: Vec<String> = (0..20).map(|n| format!("{n:0>250}")).collect();
    for broken in [
        scopes(&["read write"]),
        scopes(&["read", "read"]),
        scopes(&[""]),
        scopes(&["quo\"te"]),
        too_many,
        too_long,
        too_much,
    ] {
        assert_eq!(
            token_request(
                TOKEN_URL,
                client,
                Grant::ClientCredentials { scopes: &broken }
            )
            .err(),
            Some(InvalidRequest::Scopes)
        );
    }

    for url in [
        "http://provider.example/token",
        "https://127.0.0.1/token",
        "",
    ] {
        assert_eq!(
            token_request(url, client, Grant::ClientCredentials { scopes: &[] }).err(),
            Some(InvalidRequest::Endpoint)
        );
    }
}

/// Slack and Shopify want commas. A comma is a legal character of a scope, so
/// one entry with commas in it reaches them unchanged.
#[test]
fn scopes_joined_with_commas_can_be_one_entry() {
    let joined = scopes(&["chat:write,channels:read"]);
    let url = authorization("https://provider.example/authorize", &joined)
        .url()
        .expect("a valid authorization URL");
    let url = url::Url::parse(&url).expect("an absolute URL");
    assert!(
        url.query_pairs()
            .any(|(name, value)| name == "scope" && value == "chat:write,channels:read")
    );
}

#[test]
fn the_authorization_url_keeps_the_parameters_of_the_provider() {
    let requested = scopes(&["read", "write"]);
    let url = authorization(
        "https://provider.example/authorize?access_type=offline&prompt=consent",
        &requested,
    )
    .url()
    .expect("a valid authorization URL");
    let url = url::Url::parse(&url).expect("an absolute URL");
    let pairs: Vec<(Cow<'_, str>, Cow<'_, str>)> = url.query_pairs().collect();
    assert_eq!(
        pairs
            .iter()
            .map(|(name, value)| (name.as_ref(), value.as_ref()))
            .collect::<Vec<_>>(),
        [
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("response_type", "code"),
            ("client_id", "client"),
            ("redirect_uri", "https://app.example/callback"),
            ("scope", "read write"),
            ("state", "state"),
            ("code_challenge", "challenge"),
            ("code_challenge_method", "S256"),
        ]
    );
}

#[test]
fn an_authorization_endpoint_that_cannot_be_used_is_refused() {
    for auth_url in [
        "://auth-url-diagnostic-canary",
        "http://provider.example/authorize",
        "https://localhost/authorize",
        "https://127.0.0.1/authorize",
        "https://user@provider.example/authorize",
        "https://provider.example/authorize#fragment",
        "https://provider.example/authorize?state=attacker",
        "https://provider.example/authorize?scope=everything",
    ] {
        assert_eq!(
            authorization(auth_url, &[]).url(),
            Err(InvalidRequest::Endpoint),
            "{auth_url}"
        );
    }

    let long = format!(
        "https://provider.example/authorize?pad={}",
        "a".repeat(OAUTH_ENDPOINT_MAX_BYTES - 60)
    );
    assert!(OAuthServerEndpoint::parse(&long).is_ok());
    assert_eq!(
        authorization(&long, &[]).url(),
        Err(InvalidRequest::Endpoint),
        "the finished URL is bounded too"
    );
}

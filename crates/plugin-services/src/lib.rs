//! # nebula-plugin-services
//!
//! The services Nebula knows by name: **`github`**, **`google`**,
//! **`microsoft`** and **`slack`**. Each is a plugin of its own that contributes
//! the credential type of the service, so that the user enters the application
//! they registered there and no addresses, and a slot that asks for a GitHub
//! account takes nothing else.
//!
//! | Type | Service |
//! |---|---|
//! | [`GitHubOAuth2Credential`] (`github.oauth2`) | GitHub.com, an OAuth app or a GitHub App |
//! | [`GoogleOAuth2Credential`] (`google.oauth2`) | Google APIs |
//! | [`MicrosoftOAuth2Credential`] (`microsoft.oauth2`) | Microsoft Graph and other APIs behind Microsoft Entra ID |
//! | [`SlackOAuth2Credential`] (`slack.oauth2`) | Slack, as the bot of an app |
//!
//! A type is its form and an [`OAuth2Service`](nebula_credential::OAuth2Service);
//! the login and the renewal are the ones every OAuth2 credential has. Each
//! service also tells whose account it is: Google and Microsoft with the login
//! itself, GitHub and Slack when asked, which checks the token as well
//! ([`OAuth2Whoami`](nebula_credential::OAuth2Whoami)). The facts about a
//! service stand in its module with the page they come from.
//!
//! The plugins share a crate because none has more than a credential type yet.
//! A key belongs to its plugin and not to this crate, so a service that gets
//! actions moves to a crate of its own without a change for stored credentials.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod github;
mod google;
mod microsoft;
mod plugin;
mod scopes;
mod slack;

pub use github::{GitHubOAuth2Credential, GitHubOAuth2Properties};
pub use google::{GoogleOAuth2Credential, GoogleOAuth2Properties};
pub use microsoft::{MicrosoftOAuth2Credential, MicrosoftOAuth2Properties};
pub use plugin::ServicePlugin;
pub use slack::{SlackOAuth2Credential, SlackOAuth2Properties};

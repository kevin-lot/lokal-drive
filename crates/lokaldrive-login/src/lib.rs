//! The values of a Google login. Each one checks its text once, and a secret never shows it.

use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;

use serde::Deserialize;
use serde::Serialize;

const CLIENT_ID_SUFFIX: &str = ".apps.googleusercontent.com";
/// 32 bytes in base64url, without padding.
const PKCE_LENGTH: usize = 43;

/// A text that is not a value of a login. The message does not show the text: it can be a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLoginValue {
    #[error("the access token is empty")]
    AccessToken,
    #[error("this does not look like a Google OAuth client ID (…apps.googleusercontent.com)")]
    ClientId,
    #[error("the OAuth client secret is empty or malformed")]
    ClientSecret,
    #[error("the PKCE challenge is malformed")]
    PkceChallenge,
    #[error("the PKCE verifier is malformed")]
    PkceVerifier,
    #[error("the refresh token is empty")]
    RefreshToken,
}

/// The short-lived token of the requests.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct AccessToken(String);

impl AccessToken {
    #[must_use = "it only gives the text of the access token"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is empty.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        if text.is_empty() {
            return Err(InvalidLoginValue::AccessToken);
        }
        return Ok(Self(text.to_owned()));
    }
}

impl Debug for AccessToken {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

impl TryFrom<String> for AccessToken {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

/// The ID of the user's own OAuth client.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct ClientId(String);

impl ClientId {
    #[must_use = "it only gives the text of the client ID"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is not a name before the suffix of Google.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        let has_name = text
            .strip_suffix(CLIENT_ID_SUFFIX)
            .is_some_and(|name| return !name.is_empty());
        if !has_name || text.contains(char::is_whitespace) {
            return Err(InvalidLoginValue::ClientId);
        }
        return Ok(Self(text.to_owned()));
    }
}

impl TryFrom<String> for ClientId {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

/// The secret of the OAuth client.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct ClientSecret(String);

impl ClientSecret {
    #[must_use = "it only gives the text of the client secret"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is empty or has a space.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        if text.is_empty() || text.contains(char::is_whitespace) {
            return Err(InvalidLoginValue::ClientSecret);
        }
        return Ok(Self(text.to_owned()));
    }
}

impl Debug for ClientSecret {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

impl TryFrom<String> for ClientSecret {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

/// The code of Google in the redirect: it gives the tokens, one time.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginCode(String);

impl LoginCode {
    #[must_use = "it only gives the text of the login code"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

impl Debug for LoginCode {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

/// The random text that proves that a redirect answers our request.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginState(String);

impl LoginState {
    #[must_use = "it only gives the text of the state"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

impl Debug for LoginState {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

/// The hash of a [`PkceVerifier`]: Google gets it before the login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkceChallenge(String);

impl PkceChallenge {
    #[must_use = "it only gives the text of the challenge"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is not 32 bytes in base64url.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        if !is_pkce(text) {
            return Err(InvalidLoginValue::PkceChallenge);
        }
        return Ok(Self(text.to_owned()));
    }
}

/// The random text that proves to Google that the same program asks for the tokens.
#[derive(Clone, PartialEq, Eq)]
pub struct PkceVerifier(String);

impl PkceVerifier {
    #[must_use = "it only gives the text of the verifier"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is not 32 bytes in base64url.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        if !is_pkce(text) {
            return Err(InvalidLoginValue::PkceVerifier);
        }
        return Ok(Self(text.to_owned()));
    }
}

impl Debug for PkceVerifier {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

/// The address on this machine where Google sends the browser after the login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectUri(String);

impl RedirectUri {
    #[must_use = "it only gives the text of the URI"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

/// The stored token: it gives the access tokens.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct RefreshToken(String);

impl RefreshToken {
    #[must_use = "it only gives the text of the refresh token"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    /// Checks a text.
    ///
    /// # Errors
    /// Fails when the text is empty.
    pub fn new(text: &str) -> Result<Self, InvalidLoginValue> {
        if text.is_empty() {
            return Err(InvalidLoginValue::RefreshToken);
        }
        return Ok(Self(text.to_owned()));
    }
}

impl Debug for RefreshToken {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

impl TryFrom<String> for RefreshToken {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

fn is_pkce(text: &str) -> bool {
    return text.len() == PKCE_LENGTH
        && text
            .bytes()
            .all(|byte| return byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_and_a_verifier_are_32_bytes_in_base64url() {
        let good = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            PkceChallenge::new(good).unwrap().as_str(),
            good
        );
        assert_eq!(
            PkceVerifier::new(good).unwrap().as_str(),
            good
        );
        for bad in [
            "",
            "short",
            &"v".repeat(44),
            &"+".repeat(43),
        ] {
            assert_eq!(
                PkceChallenge::new(bad),
                Err(InvalidLoginValue::PkceChallenge)
            );
            assert_eq!(
                PkceVerifier::new(bad),
                Err(InvalidLoginValue::PkceVerifier)
            );
        }
    }

    #[test]
    fn a_client_id_has_a_name_and_the_suffix_of_google() {
        let id = ClientId::new("123-abc.apps.googleusercontent.com").unwrap();
        assert_eq!(
            id.as_str(),
            "123-abc.apps.googleusercontent.com"
        );
        for text in [
            "",
            "123-abc",
            ".apps.googleusercontent.com",
            "123 abc.apps.googleusercontent.com",
        ] {
            assert_eq!(
                ClientId::new(text),
                Err(InvalidLoginValue::ClientId)
            );
        }
    }

    #[test]
    fn a_secret_does_not_show_its_text() {
        let shown = [
            format!(
                "{:?}",
                AccessToken::new("hidden").unwrap()
            ),
            format!(
                "{:?}",
                ClientSecret::new("hidden").unwrap()
            ),
            format!("{:?}", LoginCode::new("hidden")),
            format!("{:?}", LoginState::new("hidden")),
            format!(
                "{:?}",
                PkceVerifier::new(&"v".repeat(43)).unwrap()
            ),
            format!(
                "{:?}",
                RefreshToken::new("hidden").unwrap()
            ),
        ];
        assert_eq!(shown, ["<redacted>"; 6]);
        let error = serde_json::from_str::<ClientSecret>("\"hidden text\"").unwrap_err();
        assert!(
            !error.to_string().contains("hidden"),
            "{error}"
        );
    }

    #[test]
    fn a_secret_is_not_empty() {
        AccessToken::new("").unwrap_err();
        ClientSecret::new("").unwrap_err();
        ClientSecret::new("a b").unwrap_err();
        RefreshToken::new("").unwrap_err();
    }

    #[test]
    fn a_value_is_a_text_in_json() {
        let token = RefreshToken::new("rt").unwrap();
        assert_eq!(
            serde_json::to_string(&token).unwrap(),
            "\"rt\""
        );
        assert_eq!(
            serde_json::from_str::<RefreshToken>("\"rt\"").unwrap(),
            token
        );
        serde_json::from_str::<RefreshToken>("\"\"").unwrap_err();
    }
}

//! The values of a Google login. Each one checks its text once, and a secret never shows it.

use std::fmt;
use std::fmt::{
    Debug,
    Formatter,
};

use serde::{
    Deserialize,
    Serialize,
};

const CLIENT_ID_SUFFIX: &str = ".apps.googleusercontent.com";

/// A text that is not a value of a login. The message does not show the text: it can be a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLoginValue {
    #[error("the access token is empty")]
    AccessToken,
    #[error("this does not look like a Google OAuth client ID (…apps.googleusercontent.com)")]
    ClientId,
    #[error("the OAuth client secret is empty or malformed")]
    ClientSecret,
    #[error("the refresh token is empty")]
    RefreshToken,
}

/// The short-lived token of the requests.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct AccessToken(String);

impl AccessToken {
    #[must_use]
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
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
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
    #[must_use]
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
    #[must_use]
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
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

impl TryFrom<String> for ClientSecret {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

/// The stored token: it gives the access tokens.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct RefreshToken(String);

impl RefreshToken {
    #[must_use]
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
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        return f.write_str("<redacted>");
    }
}

impl TryFrom<String> for RefreshToken {
    type Error = InvalidLoginValue;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        return Self::new(&text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_id_has_a_name_and_the_suffix_of_google() {
        let id = ClientId::new("123-abc.apps.googleusercontent.com").unwrap();
        assert_eq!(id.as_str(), "123-abc.apps.googleusercontent.com");
        for text in [
            "",
            "123-abc",
            ".apps.googleusercontent.com",
            "123 abc.apps.googleusercontent.com",
        ] {
            assert_eq!(ClientId::new(text), Err(InvalidLoginValue::ClientId));
        }
    }

    #[test]
    fn a_secret_does_not_show_its_text() {
        let shown = [
            format!("{:?}", AccessToken::new("hidden").unwrap()),
            format!("{:?}", ClientSecret::new("hidden").unwrap()),
            format!("{:?}", RefreshToken::new("hidden").unwrap()),
        ];
        assert_eq!(shown, ["<redacted>"; 3]);
        let error = serde_json::from_str::<ClientSecret>("\"hidden text\"").unwrap_err();
        assert!(!error.to_string().contains("hidden"), "{error}");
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
        assert_eq!(serde_json::to_string(&token).unwrap(), "\"rt\"");
        assert_eq!(
            serde_json::from_str::<RefreshToken>("\"rt\"").unwrap(),
            token
        );
        serde_json::from_str::<RefreshToken>("\"\"").unwrap_err();
    }
}

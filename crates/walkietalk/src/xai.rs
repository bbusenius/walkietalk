//! Shared plumbing for xAI speech endpoints: which credential to use and
//! how to retry once after a rejected plan sign-in.

use crate::credentials::{Credentials, Secret};
use crate::plan_login::{PlanLogin, SignInNeeded};

pub const API_BASE: &str = "https://api.x.ai";

/// How a request to xAI is authorized. The two never substitute for each other.
#[derive(Debug, Clone)]
pub enum Auth {
    /// walkietalk's own Grok plan sign-in (`walkietalk login`).
    Login(PlanLogin),
    /// A billed API key held in the named variable.
    Key { env: String, creds: Credentials },
}

/// Whether an error body is xAI's "Incorrect API key" refusal, which it
/// sends with HTTP 400 for a token it does not accept.
pub fn says_incorrect_key(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .to_lowercase()
        .contains("incorrect api key")
}

impl Auth {
    pub fn describe(&self) -> String {
        match self {
            Auth::Login(_) => "Grok plan sign-in".into(),
            Auth::Key { env, .. } => format!("{env}, billed API"),
        }
    }

    /// Check credentials exist, without network access.
    pub fn check(&self) -> anyhow::Result<()> {
        match self {
            Auth::Login(login) => login.check(),
            Auth::Key { env, creds } => creds.token(env).map(|_| ()),
        }
    }

    pub async fn token(&self, client: &reqwest::Client) -> anyhow::Result<Secret> {
        match self {
            Auth::Login(login) => login.token(client).await,
            Auth::Key { env, creds } => creds.token(env),
        }
    }

    /// Whether an HTTP response means the credential was refused, given
    /// whether its body was the "Incorrect API key" refusal.
    pub fn refused(&self, status: u16, incorrect_key: bool) -> bool {
        match self {
            Auth::Login(_) => matches!(status, 401 | 403) || (status == 400 && incorrect_key),
            Auth::Key { .. } => matches!(status, 401 | 403),
        }
    }

    /// A fresh token after `rejected` was refused, for a plan sign-in only.
    pub async fn retry_token(
        &self,
        client: &reqwest::Client,
        rejected: &Secret,
    ) -> Option<anyhow::Result<Secret>> {
        match self {
            Auth::Login(login) => Some(login.refresh(client, rejected).await),
            Auth::Key { .. } => None,
        }
    }

    /// The error for a refused credential. A refused plan sign-in can only
    /// be fixed by signing in again, so it stops the bridge.
    pub fn refusal(&self, what: &str, status: u16) -> anyhow::Error {
        match self {
            Auth::Login(_) => SignInNeeded::new(format!(
                "{what} refused the Grok plan sign-in (HTTP {status})"
            ))
            .into(),
            Auth::Key { .. } => {
                anyhow::anyhow!("{what} refused access (HTTP {status}); {}", self.remedy())
            }
        }
    }

    /// The fix to suggest when access is refused.
    pub fn remedy(&self) -> &'static str {
        match self {
            Auth::Login(_) => "run `walkietalk login`; API keys are never used for this backend",
            Auth::Key { .. } => {
                "check the billed API key; a Grok login is never used for this backend"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incorrect_key_400_is_a_refusal_only_for_the_plan_sign_in() {
        let login = Auth::Login(PlanLogin::at("unused".into()));
        let key = Auth::Key {
            env: "XAI_API_KEY".into(),
            creds: Credentials::for_tests(&[], |_| None),
        };
        assert!(says_incorrect_key(
            br#"{"error":"Incorrect API key provided: xai-****"}"#
        ));
        assert!(says_incorrect_key(b"INCORRECT API KEY"));
        assert!(!says_incorrect_key(br#"{"error":"bad voice"}"#));
        assert!(login.refused(400, true));
        assert!(!login.refused(400, false));
        assert!(login.refused(401, false) && login.refused(403, false));
        assert!(!login.refused(500, true));
        assert!(!key.refused(400, true));
        assert!(key.refused(401, false) && key.refused(403, false));
    }
}

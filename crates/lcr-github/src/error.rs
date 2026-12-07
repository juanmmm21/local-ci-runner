use thiserror::Error;

#[derive(Debug, Error)]
pub enum GithubError {
    #[error("the GitHub App private key is not a valid RSA key in PEM format: {0}")]
    InvalidPrivateKey(#[source] jsonwebtoken::errors::Error),

    #[error("the GitHub App id is empty")]
    EmptyAppId,

    #[error("could not sign the GitHub App JWT: {0}")]
    Signing(#[source] jsonwebtoken::errors::Error),

    #[error("could not build the HTTP client: {0}")]
    Client(#[source] reqwest::Error),

    #[error("request to {endpoint} failed: {source}")]
    Http {
        endpoint: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("GitHub answered {status} to {endpoint}: {message}")]
    Api {
        endpoint: String,
        status: u16,
        message: String,
    },

    #[error("the GitHub App is not installed on {repository}")]
    NotInstalled { repository: String },

    #[error("could not encode the request to {endpoint}: {reason}")]
    Encode { endpoint: String, reason: String },

    #[error("unexpected answer from {endpoint}: {reason}")]
    UnexpectedResponse { endpoint: String, reason: String },
}

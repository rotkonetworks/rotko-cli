use thiserror::Error;

#[derive(Debug, Error)]
pub enum RotkoError {
    #[error("{0}")]
    Api(String),
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Pay(String),
    #[error("order {0} is {1}")]
    OrderTerminal(String, String),
    #[error("timed out waiting for order {0}")]
    Timeout(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

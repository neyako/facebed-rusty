use crate::fetch::MAX_PAGE_BYTES;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FacebedError {
    #[error("no data: {0}")]
    NoData(String),

    /// Facebook ignored the session cookie. Unlike [`Self::NoData`] this is
    /// evidence against the account, not the content.
    #[error("login wall: {0}")]
    LoginWall(String),

    #[error("parse: {message}")]
    Parse {
        message: String,
        html: Option<String>,
        url: Option<String>,
    },

    #[error("http: {0}")]
    Http(#[from] reqwest::Error),

    #[error("rate limited")]
    RateLimited { retry_after: Option<u64> },

    #[error("checkpoint")]
    Checkpointed,
}

impl FacebedError {
    pub fn parse(msg: impl Into<String>) -> Self {
        Self::Parse {
            message: msg.into(),
            html: None,
            url: None,
        }
    }

    pub fn parse_with(msg: impl Into<String>, html: String, url: String) -> Self {
        let mut message = msg.into();
        // The missing data is probably past the cut; don't upload the rest.
        let cut = html.len() >= MAX_PAGE_BYTES;
        if cut {
            message.push_str(" (page cut at the size limit)");
        }
        Self::Parse {
            message,
            html: (!cut).then_some(html),
            url: Some(url),
        }
    }

    pub fn no_data(msg: impl Into<String>) -> Self {
        Self::NoData(msg.into())
    }

    pub fn rate_limited(retry_after: Option<u64>) -> Self {
        Self::RateLimited { retry_after }
    }

    pub fn checkpointed() -> Self {
        Self::Checkpointed
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::NoData(_)
            | Self::LoginWall(_)
            | Self::RateLimited { .. }
            | Self::Checkpointed => "C",
            Self::Parse { .. } => "P",
            Self::Http(_) => "U",
        }
    }
}

pub type FacebedResult<T> = Result<T, FacebedError>;

#[cfg(test)]
mod tests {
    use super::FacebedError;

    #[test]
    fn rate_limit_and_checkpoint_render_as_c() {
        assert_eq!(FacebedError::rate_limited(Some(30)).error_code(), "C");
        assert_eq!(FacebedError::checkpointed().error_code(), "C");
    }
}

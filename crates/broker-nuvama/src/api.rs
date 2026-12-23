//! Nuvama (API Connect) hosts and the header set every request sends.
//!
//! Ported from OpenAlgo's broker/nuvama/api/baseurl.py (commit 701f303),
//! which took them from Nuvama's official Python SDK `APIConnect` 2.0.12
//! (`constants/constants.py`, `APIConnect/http.py`).

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};

pub const BASE_LOGIN: &str = "https://nc.nuvamawealth.com/edelmw-login/login/";
pub const BASE_EQ: &str = "https://nc.nuvamawealth.com/edelmw-eq/eq/";
pub const BASE_CONTENT: &str = "https://nc.nuvamawealth.com/edelmw-content/content/";
/// The page you log in on; Nuvama then redirects to the app's redirect URL
/// with `request_id`.
pub const LOGIN_PAGE: &str = "https://www.nuvamawealth.com/api-connect/login";

/// The app id key the SDK starts every session with (`APIConnect.__init__`).
/// The server answers the login with the key this session uses, in the
/// `AppIdKey` response header.
pub const INITIAL_APP_ID_KEY: &str = concat!(
    "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJhcHAiOjAsImZmIjoiVyIsImJkIjoid2ViLXBjIiwibmJmIjoxNzg1NDI3NDM5",
    "LCJzcmMiOiJlbXRtdyIsImF2IjoiMi4wLjEyIiwiYXBwaWQiOiI1NDc3ZjFhMGVhYTMxN2I3YTY1ZTk2NGY3ZDliNTNmNiIsImlzcyI6",
    "ImVtdCIsImV4cCI6MTc4NTQzNjIwMCwiaWF0IjoxNzg1NDI3NzM5fQ.I-BZnbG-Xsvvk23dvTsgxQhCGm0Ph0qtwCxmidwgUuM"
);

/// The login page for this API key.
pub fn login_page_url(api_key: &str) -> String {
    let mut url = reqwest::Url::parse(LOGIN_PAGE).expect("LOGIN_PAGE is a valid URL");
    url.query_pairs_mut().append_pair("api_key", api_key);
    url.into()
}

/// The values a request may carry. `None` leaves the header out.
#[derive(Default)]
pub(crate) struct Headers<'a> {
    pub authorization: Option<&'a str>,
    pub source: Option<&'a str>,
    pub source_token: Option<&'a str>,
    pub app_id_key: Option<&'a str>,
}

impl Headers<'_> {
    /// The header map, with every credential marked sensitive so it is never
    /// printed by `Debug`. Fails only on a value that cannot be a header.
    pub fn build(&self) -> Result<HeaderMap, reqwest::header::InvalidHeaderValue> {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let pairs = [
            ("authorization", self.authorization),
            ("source", self.source),
            ("sourcetoken", self.source_token),
            ("appidkey", self.app_id_key),
        ];
        for (name, value) in pairs {
            if let Some(v) = value {
                let mut v = HeaderValue::from_str(v)?;
                v.set_sensitive(true);
                h.insert(HeaderName::from_static(name), v);
            }
        }
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_page_carries_the_api_key() {
        assert_eq!(
            login_page_url("key 1&x"),
            "https://www.nuvamawealth.com/api-connect/login?api_key=key+1%26x"
        );
    }

    #[test]
    fn headers_are_sensitive_and_optional() {
        let h = Headers {
            source: Some("the-api-key"),
            app_id_key: Some(INITIAL_APP_ID_KEY),
            ..Headers::default()
        }
        .build()
        .unwrap();
        assert!(h.get("authorization").is_none());
        assert!(h.get("sourcetoken").is_none());
        assert!(h["source"].is_sensitive());
        assert!(!format!("{h:?}").contains("the-api-key"));
    }
}

//! Bounded, inert representations of untrusted DeepSeek search results.
use crate::Error;
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub count: u8,
    pub original_question: Option<String>,
    pub localization: Option<std::net::IpAddr>,
    pub include_content: bool,
}
impl Options {
    pub fn request_json(&self, query: &str) -> Result<serde_json::Value, Error> {
        self.validate()?;
        if query.trim().is_empty() || query.chars().count() > 128 {
            return Err(Error::InvalidInput);
        }
        let mut body = serde_json::json!({"query":query,"count":self.count,"need_content":self.include_content});
        if let Some(question) = &self.original_question {
            body["ori_question"] = serde_json::json!(question);
        }
        if let Some(ip) = self.localization {
            body["localization"] = serde_json::json!(ip.to_string());
        }
        Ok(body)
    }
    pub fn validate(&self) -> Result<(), Error> {
        if !(1..=50).contains(&self.count)
            || self.original_question.as_ref().is_some_and(|question| {
                question.trim().is_empty() || question.chars().count() > 128
            })
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }
    pub fn from_inputs(
        count: &str,
        question: &str,
        localization: &str,
        include_content: bool,
    ) -> Result<Self, Error> {
        let count = count.parse::<u8>().map_err(|_| Error::InvalidInput)?;
        if !(1..=50).contains(&count) {
            return Err(Error::InvalidInput);
        }
        let original_question = if question.is_empty() {
            None
        } else {
            if question.trim().is_empty() || question.chars().count() > 128 {
                return Err(Error::InvalidInput);
            }
            Some(question.to_owned())
        };
        let localization = if localization.is_empty() {
            None
        } else {
            Some(localization.parse().map_err(|_| Error::InvalidInput)?)
        };
        Ok(Self {
            count,
            original_question,
            localization,
            include_content,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub summary: String,
    pub content: String,
}
#[derive(Deserialize)]
struct SearchResponse {
    results: Vec<RawItem>,
}
#[derive(Deserialize)]
struct RawItem {
    title: String,
    url: String,
    snippet: String,
    summary: String,
    content: String,
}
#[derive(Deserialize)]
struct RawPage {
    title: String,
    content: String,
}
const MAX_SEARCH_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn parse_json_no_error(bytes: &[u8]) -> Result<serde_json::Value, Error> {
    if bytes.len() > MAX_SEARCH_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Error::ProviderFailed);
    }
    Ok(value)
}

pub fn bounded(value: &str, max: usize) -> String {
    let mut output: String = value.chars().filter(|ch| (!ch.is_control() || matches!(ch, '\n' | '\t')) && !matches!(*ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(max + 1).collect();
    if output.chars().count() > max {
        output = output.chars().take(max).collect();
        output.push('…');
    }
    output
}
/// Sanitize invalid result URLs for display without turning them into a
/// different, fetchable URL. Only an unchanged valid URL may be fetched.
pub fn result_url(value: &str) -> String {
    if valid_url(value) {
        value.to_owned()
    } else {
        format!("[Invalid URL / 无效网址] {}", bounded(value, 8192))
    }
}
pub fn parse_search(bytes: &[u8], requested: u8) -> Result<Vec<Item>, Error> {
    let value = parse_json_no_error(bytes)?;
    let response: SearchResponse =
        serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
    if !(1..=50).contains(&requested) || response.results.len() > usize::from(requested) {
        return Err(Error::InvalidResponse);
    }
    Ok(response
        .results
        .into_iter()
        .map(|item| Item {
            title: bounded(&item.title, 300),
            url: result_url(&item.url),
            snippet: bounded(&item.snippet, 1500),
            summary: bounded(&item.summary, 4000),
            content: bounded(&item.content, 32000),
        })
        .collect())
}
pub fn parse_page(bytes: &[u8]) -> Result<(String, String), Error> {
    let value = parse_json_no_error(bytes)?;
    let page: RawPage = serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
    Ok((bounded(&page.title, 300), bounded(&page.content, 32000)))
}
pub fn valid_url(value: &str) -> bool {
    value.trim() == value
        && !value.chars().any(|ch| ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        && value.chars().count() <= 8192
        && url::Url::parse(value).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_urls_and_sanitizes_results() {
        assert!(valid_url("https://example.test/a"));
        assert!(!valid_url("http://user:pass@example.test"));
        assert!(!valid_url("javascript:alert(1)"));
        assert!(!valid_url("https://example.test/\npath"));
        assert!(!valid_url(" https://example.test/"));
        let input = br#"{"results":[{"title":"abc\u202e","url":"https://example.test","snippet":"ok","summary":"","content":""}]}"#;
        assert_eq!(parse_search(input, 1).unwrap()[0].title, "abc");
        assert_eq!(
            parse_search(br#"{"error":{"message":"x"}}"#, 1),
            Err(Error::ProviderFailed)
        );
        assert_eq!(
            parse_page(br#"{"error":{"message":"x"}}"#),
            Err(Error::ProviderFailed)
        );
        assert_eq!(
            parse_page(br#"{"title":"hi\u202e","content":"body\u0007ok"}"#).unwrap(),
            ("hi".into(), "bodyok".into())
        );
        for unsafe_url in [
            "https://example.test/\nprivate",
            "https://example.test/\u{202e}path",
            " https://example.test/",
        ] {
            let displayed = result_url(unsafe_url);
            assert!(!valid_url(&displayed));
            assert!(displayed.starts_with("[Invalid URL"));
        }
        let long = format!("https://example.test/{}", "a".repeat(8193));
        assert!(!valid_url(&result_url(&long)));
        assert_eq!(
            result_url("https://example.test/a"),
            "https://example.test/a"
        );
    }
    #[test]
    fn validates_optional_parameters() {
        let options = Options::from_inputs("50", "question", "2001:db8::1", true).unwrap();
        assert_eq!(options.count, 50);
        assert!(options.localization.is_some());
        let body = options.request_json("search").unwrap();
        assert_eq!(body["count"], 50);
        assert_eq!(body["ori_question"], "question");
        assert_eq!(body["localization"], "2001:db8::1");
        assert!(
            Options::from_inputs("5", "", "", false)
                .unwrap()
                .request_json("q")
                .unwrap()
                .get("localization")
                .is_none()
        );
        assert!(Options::from_inputs("0", "", "", false).is_err());
        assert!(Options::from_inputs("51", "", "", false).is_err());
        assert!(Options::from_inputs("5", " ", "", false).is_err());
        assert!(Options::from_inputs("5", "", "not an ip", false).is_err());
    }
    #[test]
    fn response_count_tracks_requested_limit() {
        let item = serde_json::json!({"title":"x", "url":"https://example.test", "snippet":"", "summary":"", "content":""});
        let bytes = serde_json::to_vec(&serde_json::json!({"results": vec![item; 6]})).unwrap();
        assert!(parse_search(&bytes, 5).is_err());
        assert_eq!(parse_search(&bytes, 6).unwrap().len(), 6);
    }
}

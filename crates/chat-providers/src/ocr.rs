//! Bounded DeepSeek OCR response validation shared by client transports.
use crate::Error;

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Page {
    pub index: usize,
    pub text: String,
    pub finish_reason: String,
}
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ResultPages {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub purpose: String,
    pub page_count: usize,
    pub pages: Vec<Page>,
    pub usage: Usage,
}
#[derive(Clone, Debug, serde::Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

pub fn parse(bytes: &[u8], purpose: &str) -> Result<ResultPages, Error> {
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(Error::ResponseTooLarge);
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Error::ProviderFailed);
    }
    let result: ResultPages = serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
    if !matches!(purpose, "text_recognition" | "rich_layout_recognition")
        || result.id.trim().is_empty()
        || result.object != "ocr.result"
        || result.purpose != purpose
        || result.page_count == 0
        || result.page_count != result.pages.len()
        || result.page_count > 1000
        || result.pages.iter().enumerate().any(|(i, page)| {
            page.index != i || !matches!(page.finish_reason.as_str(), "stop" | "length")
        })
    {
        return Err(Error::InvalidResponse);
    }
    Ok(result)
}

/// Preserve the incomplete-page marker when transferring OCR into a prompt.
pub fn append_page(draft: &str, page: &Page, limit: usize) -> Result<String, Error> {
    let separator = if draft.is_empty() { "" } else { "\n" };
    let marker = if page.finish_reason == "length" {
        "[OCR page incomplete / OCR 页面不完整]\n"
    } else {
        ""
    };
    if draft
        .len()
        .saturating_add(separator.len())
        .saturating_add(marker.len())
        .saturating_add(page.text.len())
        > limit
    {
        return Err(Error::RequestTooLarge);
    }
    Ok(format!("{draft}{separator}{marker}{}", page.text))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_page_order_and_provider_errors() {
        let body = br#"\n{"id":"ocr-1","object":"ocr.result","created":1,"purpose":"text_recognition","page_count":1,"pages":[{"index":0,"text":"hello","finish_reason":"length"}],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}"#;
        // The service may send keepalive newlines before the JSON body.
        let body = [&b"\n\n"[..], &body[2..]].concat();
        assert_eq!(
            parse(&body, "text_recognition").unwrap().pages[0].finish_reason,
            "length"
        );
        assert!(parse(&body, "rich_layout_recognition").is_err());
        assert!(parse(br#"{"error":{"message":"failed"}}"#, "text_recognition").is_err());
        let invalid = String::from_utf8(body.to_vec())
            .unwrap()
            .replace("\"index\":0", "\"index\":1");
        assert!(parse(invalid.as_bytes(), "text_recognition").is_err());
        let page = parse(&body, "text_recognition").unwrap().pages.remove(0);
        assert!(
            append_page("question", &page, 1024)
                .unwrap()
                .contains("OCR page incomplete")
        );
        assert_eq!(
            append_page("question", &page, 10),
            Err(Error::RequestTooLarge)
        );
    }
}

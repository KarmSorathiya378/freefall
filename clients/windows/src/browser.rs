//! Resolve direct user requests before starting a Freefall session.

use std::fmt::Write;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request<'a> {
    Site(&'static str),
    Search(&'a str),
}

pub(crate) fn request(text: &str) -> Option<Request<'_>> {
    let text = text.trim();
    if text.chars().any(char::is_control) {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let (text, lower) = if let Some(rest) = lower.strip_prefix("please ") {
        (&text["please ".len()..], rest)
    } else {
        (text, lower.as_str())
    };
    for prefix in ["search the web for ", "search web for "] {
        if lower.starts_with(prefix) {
            return search(&text[prefix.len()..]);
        }
    }
    let name = lower.strip_prefix("open ")?.trim().trim_end_matches(['.', '!']).trim();
    let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let site = normalized
        .strip_suffix(" website")
        .or_else(|| normalized.strip_suffix(" in the browser"))
        .or_else(|| normalized.strip_suffix(" in my browser"))
        .or_else(|| normalized.strip_suffix(" in browser"))
        .unwrap_or(&normalized);
    match site {
        "youtube" | "you tube" | "youtube.com" | "www.youtube.com" => Some(Request::Site("https://www.youtube.com/")),
        "linkedin" | "linked in" | "linked" | "linkedin.com" | "www.linkedin.com" => {
            Some(Request::Site("https://www.linkedin.com/"))
        }
        _ => None,
    }
}

fn search(query: &str) -> Option<Request<'_>> {
    let query = query.trim();
    (!query.is_empty()).then_some(Request::Search(query))
}

impl Request<'_> {
    pub(crate) fn url(&self) -> String {
        match self {
            Self::Site(url) => (*url).into(),
            Self::Search(query) => {
                let mut url = String::from("https://duckduckgo.com/?q=");
                for byte in query.bytes() {
                    if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                        url.push(char::from(byte));
                    } else {
                        // Escape UTF-8 bytes so punctuation cannot add URL parameters.
                        write!(url, "%{byte:02X}").expect("writing to a string");
                    }
                }
                url
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_sites_and_dictation_variants() {
        for (text, domain) in [
            ("Open YouTube", "https://www.youtube.com/"),
            ("Please open You Tube in the browser.", "https://www.youtube.com/"),
            ("open youtube.com.", "https://www.youtube.com/"),
            ("open LinkedIn", "https://www.linkedin.com/"),
            ("open linked in!", "https://www.linkedin.com/"),
            ("open linked", "https://www.linkedin.com/"),
        ] {
            assert_eq!(request(text), Some(Request::Site(domain)), "{text}");
        }
    }

    #[test]
    fn requires_web_intent_for_search_and_encodes_the_query() {
        let result = request("search the web for Café & q=other#x").unwrap();
        assert_eq!(
            result.url(),
            "https://duckduckgo.com/?q=Caf%C3%A9%20%26%20q%3Dother%23x"
        );
        for text in [
            "open Photos",
            "open YouTube app",
            "open LinkedIn and send a message",
            "open LinkedIn and send a message in the browser",
            "open the British Library website",
            "open youtube.example",
            "open file:///C:/Windows/System32/cmd.exe",
            "search the web for   ",
            "open YouTube\nthen close it",
        ] {
            assert_eq!(request(text), None, "{text}");
        }
    }
}

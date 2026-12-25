use url::Url;

const FB_BASE: &str = "https://www.facebook.com";

/// Query keys we strip from any URL before fetching. Mobile/sharing junk.
fn is_drop_key(key: &str) -> bool {
    key.starts_with("__cft__")
        || key.starts_with("utm_")
        || matches!(
            key,
            "fs" | "mibextid"
                | "rdid"
                | "share_url"
                | "paipv"
                | "_rdc"
                | "_rdr"
                | "fbclid"
                | "eav"
                | "refsrc"
                | "_ft_"
                | "__tn__"
                | "__xts__"
                | "__xts__[0]"
                | "fref"
                | "hc_ref"
                | "hc_location"
                | "notif_id"
                | "notif_t"
                | "ref"
                | "sfnsn"
                | "wtsid"
        )
}

/// Keep only query pairs matching `keep`, returning the Facebook-relative path
/// and query (or `None` if `input` does not parse as a URL).
pub fn filter_query(input: &str, keep: impl Fn(&str) -> bool) -> Option<String> {
    let parsed = Url::parse(&ensure_absolute(input)).ok()?;
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| keep(k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let mut path = parsed.path().trim_start_matches('/').to_owned();
    if !kept.is_empty() {
        let mut tmp = Url::parse(FB_BASE).unwrap();
        {
            let mut qp = tmp.query_pairs_mut();
            for (k, v) in &kept {
                qp.append_pair(k, v);
            }
        }
        if let Some(q) = tmp.query() {
            path.push('?');
            path.push_str(q);
        }
    }
    Some(path)
}

/// Returns the path-and-query portion of the cleaned URL, with `https://www.facebook.com/` stripped.
/// Accepts an absolute facebook URL, a path with query, or a bare path.
pub fn clean_path(input: &str) -> String {
    filter_query(input, |k| !is_drop_key(k)).unwrap_or_else(|| strip_prefix(input).to_owned())
}

/// Cache identity of a cleaned path: `x/posts/1/?a=b` and `x/posts/1?a=b` are
/// one post. Only a key: the URL fetched keeps its slash.
pub fn cache_path(path: &str) -> String {
    path.replacen("/?", "?", 1).trim_matches('/').to_owned()
}

pub fn ensure_absolute(input: &str) -> String {
    if input.starts_with("http://") || input.starts_with("https://") {
        input.to_owned()
    } else {
        format!("{}/{}", FB_BASE, input.trim_start_matches('/'))
    }
}

/// True for Facebook page hosts. Matches `facebook.com` and any subdomain,
/// but not lookalikes such as `evilfacebook.com`.
pub fn is_facebook_page_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "facebook.com" || host.ends_with(".facebook.com")
}

/// True for hosts that may serve Facebook media.
pub fn is_facebook_media_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    is_facebook_page_host(&host) || host == "fbcdn.net" || host.ends_with(".fbcdn.net")
}

/// True iff `url` parses, is absolute, and its host is a Facebook page host.
pub fn is_facebook_page_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(is_facebook_page_host))
        .unwrap_or(false)
}

fn strip_prefix(s: &str) -> &str {
    s.trim_start_matches("https://www.facebook.com/")
        .trim_start_matches("http://www.facebook.com/")
        .trim_start_matches('/')
}

/// If the input URL has a `share_url=` param, return that URL (after recursive clean).
/// Useful when mobile wraps the real URL in tracking shell.
pub fn extract_share_url(input: &str) -> Option<String> {
    let absolute = ensure_absolute(input);
    let parsed = Url::parse(&absolute).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "share_url"
            && (v.starts_with("https://www.facebook.com/")
                || v.starts_with("http://www.facebook.com/"))
        {
            return Some(clean_path(&v));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracking() {
        let cleaned = clean_path("reel/4021106584686167/?fs=e&mibextid=wwXIfr&rdid=fNtJxhQSQmj6KME6&share_url=https%3A%2F%2Fwww.facebook.com%2Fshare%2Fr%2F18gjrJPZqj%2F");
        assert_eq!(cleaned, "reel/4021106584686167/");
    }

    #[test]
    fn link_variants_share_a_cache_path() {
        let key = |input: &str| cache_path(&clean_path(input));
        for variant in [
            "",
            "/",
            "?fbclid=x",
            "/?utm_source=x&utm_medium=y",
            "?_rdc=1&_rdr",
        ] {
            assert_eq!(key(&format!("page/posts/1{variant}")), "page/posts/1");
        }
        assert_eq!(key("story.php/?id=1"), key("story.php?id=1"));
        // Different content or page language stays apart.
        assert_ne!(key("page/posts/1?comment_id=2"), key("page/posts/1"));
        assert_ne!(key("page/posts/1?locale=vi_VN"), key("page/posts/1"));
    }

    #[test]
    fn keeps_legitimate_query() {
        let cleaned = clean_path("story.php?story_fbid=123&id=456&fs=e");
        assert!(cleaned.contains("story_fbid=123"));
        assert!(cleaned.contains("id=456"));
        assert!(!cleaned.contains("fs="));
    }

    #[test]
    fn share_url_extraction() {
        let s = extract_share_url(
            "reel/123/?share_url=https%3A%2F%2Fwww.facebook.com%2Fshare%2Fr%2Fabc%2F",
        );
        assert_eq!(s, Some("share/r/abc/".to_string()));
    }

    #[test]
    fn host_allowlist_accepts_facebook_rejects_lookalikes() {
        assert!(is_facebook_page_host("www.facebook.com"));
        assert!(is_facebook_page_host("m.facebook.com"));
        assert!(is_facebook_page_host("facebook.com"));
        assert!(!is_facebook_page_host("evilfacebook.com"));
        assert!(!is_facebook_page_host("facebook.com.evil.com"));
        assert!(!is_facebook_page_host("example.com"));

        assert!(is_facebook_media_host("scontent.xx.fbcdn.net"));
        assert!(!is_facebook_media_host("example.com"));

        assert!(is_facebook_page_url(
            "https://www.facebook.com/groups/1/posts/2"
        ));
        assert!(!is_facebook_page_url("https://example.com/x"));
        assert!(!is_facebook_page_url("not a url"));
    }
}
